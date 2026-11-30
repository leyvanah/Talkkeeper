// gigaam_engine/engine.rs
//
// Model lifecycle for the native GigaAM engine: where the files live, whether
// they are complete, downloading them with resume support, and loading or
// unloading the ONNX sessions.

use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};
use tokio::fs;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::model::GigaamModel;
use super::v4::GigaamV4Model;
use crate::model_integrity::{self, Pinned};

pub const MODEL_NAME: &str = "gigaam-v3-e2e-rnnt-int8";
pub const V4_MODEL_NAME: &str = "gigaam-v4-e2e-rnnt-int8";
pub const DOWNLOAD_CANCELLED_MESSAGE: &str = "Download cancelled by user";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelVersion {
    V3,
    V4,
}

impl ModelVersion {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::V3 => MODEL_NAME,
            Self::V4 => V4_MODEL_NAME,
        }
    }

    fn files(self) -> &'static [Pinned] {
        match self {
            Self::V3 => model_integrity::GIGAAM,
            Self::V4 => model_integrity::GIGAAM_V4,
        }
    }

    fn base_url(self) -> &'static str {
        match self {
            Self::V3 => model_integrity::GIGAAM_BASE,
            Self::V4 => model_integrity::GIGAAM_V4_BASE,
        }
    }

    fn total_download_bytes(self) -> u64 {
        self.files().iter().map(|file| file.size).sum()
    }
}

enum LoadedModel {
    V3(Box<GigaamModel>),
    V4(Box<GigaamV4Model>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub downloaded_mb: f64,
    pub total_mb: f64,
    pub speed_mbps: f64,
    pub percent: u8,
}

impl DownloadProgress {
    fn new(downloaded: u64, total: u64, speed_mbps: f64) -> Self {
        Self {
            downloaded_bytes: downloaded,
            total_bytes: total,
            downloaded_mb: downloaded as f64 / 1_048_576.0,
            total_mb: total as f64 / 1_048_576.0,
            speed_mbps,
            percent: if total > 0 {
                ((downloaded as f64 / total as f64) * 100.0).min(100.0) as u8
            } else {
                0
            },
        }
    }
}

/// What the settings screen needs to know about the model on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GigaamModelStatus {
    pub name: String,
    /// All files present with the expected sizes.
    pub installed: bool,
    /// Some files are present but incomplete - a download can resume.
    pub partial: bool,
    pub downloading: bool,
    pub progress: u8,
    pub loaded: bool,
    pub size_mb: u32,
    pub path: String,
}

pub struct GigaamEngine {
    version: ModelVersion,
    model_dir: PathBuf,
    model: Mutex<Option<LoadedModel>>,
    file_operation: Mutex<()>,
    downloading: AtomicBool,
    cancel_download: AtomicBool,
    progress: AtomicU8,
}

impl GigaamEngine {
    pub fn new_with_models_dir(models_dir: Option<PathBuf>) -> Result<Self> {
        Self::for_version(models_dir, ModelVersion::V3)
    }

    pub(super) fn for_version(models_dir: Option<PathBuf>, version: ModelVersion) -> Result<Self> {
        let model_dir = models_dir
            .unwrap_or_else(crate::paths::models_dir)
            .join(match version {
                ModelVersion::V3 => "gigaam",
                ModelVersion::V4 => "gigaam-v4",
            });

        if !model_dir.exists() {
            std::fs::create_dir_all(&model_dir)?;
        }
        log::info!("GigaAM model directory: {}", model_dir.display());

        Ok(Self {
            version,
            model_dir,
            model: Mutex::new(None),
            file_operation: Mutex::new(()),
            downloading: AtomicBool::new(false),
            cancel_download: AtomicBool::new(false),
            progress: AtomicU8::new(0),
        })
    }

    pub fn model_dir(&self) -> &PathBuf {
        &self.model_dir
    }

    /// Bytes already on disk, counting only files no larger than expected.
    async fn downloaded_bytes(&self) -> (u64, bool, bool) {
        let mut downloaded = 0u64;
        let mut complete = true;
        let mut any = false;

        for &Pinned {
            file: name,
            size: expected,
            ..
        } in self.version.files()
        {
            match fs::metadata(self.model_dir.join(name)).await {
                Ok(metadata) => {
                    any = true;
                    let size = metadata.len();
                    if size == expected {
                        downloaded += expected;
                    } else {
                        complete = false;
                        if size < expected {
                            downloaded += size;
                        }
                    }
                }
                Err(_) => complete = false,
            }
        }

        (downloaded, complete, any)
    }

    pub async fn status(&self) -> GigaamModelStatus {
        let (downloaded, complete, any) = self.downloaded_bytes().await;
        let downloading = self.downloading.load(Ordering::Relaxed);
        let total = self.version.total_download_bytes();

        GigaamModelStatus {
            name: self.version.name().to_string(),
            installed: complete,
            partial: any && !complete,
            downloading,
            progress: if downloading {
                self.progress.load(Ordering::Relaxed)
            } else if total > 0 {
                ((downloaded as f64 / total as f64) * 100.0) as u8
            } else {
                0
            },
            loaded: self.is_model_loaded().await,
            size_mb: (total / 1_048_576) as u32,
            path: self.model_dir.display().to_string(),
        }
    }

    pub async fn is_model_loaded(&self) -> bool {
        self.model.lock().await.is_some()
    }

    pub async fn get_current_model(&self) -> Option<String> {
        self.model
            .lock()
            .await
            .as_ref()
            .map(|_| self.version.name().to_string())
    }

    pub async fn load_model(&self) -> Result<()> {
        let _operation = self.file_operation.lock().await;
        let mut loaded = self.model.lock().await;
        if loaded.is_some() {
            return Ok(());
        }

        let (_, complete, _) = self.downloaded_bytes().await;
        if !complete {
            return Err(anyhow!(
                "GigaAM model is not downloaded yet. Download it in the settings first."
            ));
        }

        log::info!("Loading GigaAM model from {}", self.model_dir.display());
        let model_dir = self.model_dir.clone();
        for file in self.version.files() {
            model_integrity::verify_file(file, &model_dir.join(file.file)).await?;
        }

        let version = self.version;
        let model = tokio::task::spawn_blocking(move || match version {
            ModelVersion::V3 => {
                Ok::<_, anyhow::Error>(LoadedModel::V3(Box::new(GigaamModel::new(&model_dir)?)))
            }
            ModelVersion::V4 => Ok(LoadedModel::V4(Box::new(GigaamV4Model::new(&model_dir)?))),
        })
        .await
        .map_err(|e| anyhow!("GigaAM model loading task failed: {}", e))?
        .map_err(|e| anyhow!("Failed to load GigaAM model: {}", e))?;

        *loaded = Some(model);
        log::info!("GigaAM model loaded");
        Ok(())
    }

    pub async fn unload_model(&self) -> bool {
        let unloaded = self.model.lock().await.take().is_some();
        if unloaded {
            log::info!("GigaAM model unloaded");
        }
        unloaded
    }

    /// Transcribe 16 kHz mono samples with the loaded model.
    pub async fn transcribe_audio(&self, audio_data: Vec<f32>) -> Result<String> {
        Ok(self.transcribe_audio_with_words(audio_data).await?.0)
    }

    /// As [`Self::transcribe_audio`], plus when each word was said, in seconds
    /// from the start of `audio_data`. The transducer places every token on an
    /// encoder frame, so the times are good to 40 ms. `None` when there are no
    /// words or they do not spell the text.
    pub async fn transcribe_audio_with_words(
        &self,
        audio_data: Vec<f32>,
    ) -> Result<(String, Option<Vec<crate::audio::word_timing::WordTiming>>)> {
        let mut guard = self.model.lock().await;
        let model = guard
            .as_mut()
            .ok_or_else(|| anyhow!("No GigaAM model loaded. Please load the model first."))?;

        let model = match model {
            LoadedModel::V3(model) => model,
            LoadedModel::V4(model) => return Ok((model.transcribe(&audio_data)?, None)),
        };
        let result = model
            .transcribe_samples(&audio_data)
            .map_err(|e| anyhow!("GigaAM transcription failed: {}", e))?;

        let words = result.words();
        let words = (!words.is_empty() && crate::audio::word_timing::spell(&words, &result.text))
            .then_some(words);
        Ok((result.text, words))
    }

    pub fn cancel_download(&self) {
        self.cancel_download.store(true, Ordering::Relaxed);
    }

    pub async fn delete_model(&self) -> Result<()> {
        let _operation = self
            .file_operation
            .try_lock()
            .map_err(|_| anyhow!("GigaAM model files are busy"))?;
        self.unload_model().await;
        for &Pinned { file: name, .. } in self.version.files() {
            let path = self.model_dir.join(name);
            if path.exists() {
                fs::remove_file(&path)
                    .await
                    .map_err(|e| anyhow!("Failed to delete {}: {}", name, e))?;
            }
        }
        log::info!("GigaAM model files deleted");
        Ok(())
    }

    /// Download the model, resuming any partial files, reporting progress.
    pub async fn download_model(
        &self,
        progress_callback: Option<Box<dyn Fn(DownloadProgress) + Send + Sync>>,
    ) -> Result<()> {
        let _operation = self
            .file_operation
            .try_lock()
            .map_err(|_| anyhow!("GigaAM model files are busy"))?;
        if self
            .downloading
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(anyhow!("A GigaAM download is already running"));
        }
        self.cancel_download.store(false, Ordering::Relaxed);

        // Only what is left has to fit: the parts already here are resumed.
        let (downloaded, _, _) = self.downloaded_bytes().await;
        let result = match crate::disk_space::ensure_room(
            &self.model_dir,
            self.version
                .total_download_bytes()
                .saturating_sub(downloaded),
        ) {
            Err(error) => Err(error),
            Ok(()) => {
                let result = self.download_files(progress_callback).await;
                // Unfinished files stay for a resume after a network failure;
                // after the disk filled up they only hold the space a retry
                // needs.
                if result
                    .as_ref()
                    .is_err_and(|error| crate::disk_space::is_no_space(error))
                {
                    self.remove_unfinished_files().await;
                }
                result
            }
        };

        self.downloading.store(false, Ordering::SeqCst);
        self.progress.store(0, Ordering::Relaxed);
        result
    }

    /// Removes the model files that stopped short of their full size.
    async fn remove_unfinished_files(&self) {
        for &Pinned {
            file: name,
            size: expected,
            ..
        } in self.version.files()
        {
            let path = self.model_dir.join(name);
            if let Ok(metadata) = fs::metadata(&path).await {
                if metadata.len() < expected {
                    match fs::remove_file(&path).await {
                        Ok(()) => log::info!("Removed unfinished download {}", path.display()),
                        Err(error) => log::warn!(
                            "Could not remove unfinished download {}: {}",
                            path.display(),
                            error
                        ),
                    }
                }
            }
        }
    }

    async fn download_files(
        &self,
        progress_callback: Option<Box<dyn Fn(DownloadProgress) + Send + Sync>>,
    ) -> Result<()> {
        if !self.model_dir.exists() {
            fs::create_dir_all(&self.model_dir).await?;
        }

        let base_url = self.version.base_url();
        let client = crate::network_policy::client_builder(base_url)
            .tcp_nodelay(true)
            .pool_max_idle_per_host(1)
            .timeout(Duration::from_secs(3600))
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| anyhow!("Failed to create HTTP client: {}", e))?;

        let total_bytes = self.version.total_download_bytes();
        let (mut downloaded_total, _, _) = self.downloaded_bytes().await;
        let started = Instant::now();
        let mut last_report = Instant::now();

        let report = |downloaded: u64, elapsed: f64| {
            if let Some(callback) = progress_callback.as_ref() {
                let speed = if elapsed > 0.0 {
                    (downloaded as f64 / 1_048_576.0) / elapsed
                } else {
                    0.0
                };
                callback(DownloadProgress::new(downloaded, total_bytes, speed));
            }
        };

        for &Pinned {
            file: name,
            size: expected,
            ..
        } in self.version.files()
        {
            let path = self.model_dir.join(name);
            let mut existing = fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);

            if existing == expected {
                continue;
            }
            if existing > expected {
                fs::remove_file(&path)
                    .await
                    .map_err(|e| anyhow!("Failed to remove oversized {}: {}", name, e))?;
                existing = 0;
            }
            if self.cancel_download.load(Ordering::Relaxed) {
                return Err(anyhow!(DOWNLOAD_CANCELLED_MESSAGE));
            }

            log::info!(
                "Downloading GigaAM file {} (resuming from {} of {} bytes)",
                name,
                existing,
                expected
            );

            let mut request = client.get(format!("{}/{}", base_url, name));
            if existing > 0 {
                request = request.header("Range", format!("bytes={}-", existing));
            }

            let response = timeout(Duration::from_secs(30), request.send())
                .await
                .map_err(|_| anyhow!("{} timed out waiting for the server", name))?
                .map_err(|e| anyhow!("Failed to request {}: {}", name, e))?;

            if !response.status().is_success() {
                return Err(anyhow!(
                    "Download of {} failed: server answered {}",
                    name,
                    response.status()
                ));
            }

            // A server that ignores Range answers 200 with the whole file
            let resuming = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
            let announced = response.content_length().unwrap_or(0);
            let effective_start = if resuming { existing } else { 0 };
            if announced > 0 && effective_start + announced != expected {
                return Err(anyhow!(
                    "Download of {} failed: server reports {} bytes, expected {}",
                    name,
                    effective_start + announced,
                    expected
                ));
            }

            let file = if resuming {
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .await
                    .map_err(|e| anyhow!("Failed to open {} for resume: {}", name, e))?
            } else {
                downloaded_total = downloaded_total.saturating_sub(existing);
                fs::File::create(&path)
                    .await
                    .map_err(|e| anyhow!("Failed to create {}: {}", name, e))?
            };

            let mut writer = BufWriter::with_capacity(8 * 1024 * 1024, file);
            let mut stream = response.bytes_stream();

            loop {
                if self.cancel_download.load(Ordering::Relaxed) {
                    let _ = writer.flush().await;
                    return Err(anyhow!(DOWNLOAD_CANCELLED_MESSAGE));
                }

                let chunk = match timeout(Duration::from_secs(30), stream.next()).await {
                    Err(_) => return Err(anyhow!("{}: no data received for 30 seconds", name)),
                    Ok(None) => break,
                    Ok(Some(Err(error))) => {
                        return Err(anyhow!("{} transfer failed: {}", name, error))
                    }
                    Ok(Some(Ok(chunk))) => chunk,
                };

                writer.write_all(&chunk).await.map_err(|e| {
                    crate::disk_space::write_error(
                        e,
                        &self.model_dir,
                        total_bytes.saturating_sub(downloaded_total),
                        format!("Failed to write {}", name),
                    )
                })?;
                downloaded_total += chunk.len() as u64;

                if last_report.elapsed() >= Duration::from_millis(500) {
                    last_report = Instant::now();
                    let percent = if total_bytes > 0 {
                        ((downloaded_total as f64 / total_bytes as f64) * 100.0).min(99.0) as u8
                    } else {
                        0
                    };
                    self.progress.store(percent, Ordering::Relaxed);
                    report(downloaded_total, started.elapsed().as_secs_f64());
                }
            }

            writer.flush().await.map_err(|e| {
                crate::disk_space::write_error(
                    e,
                    &self.model_dir,
                    total_bytes.saturating_sub(downloaded_total),
                    format!("Failed to flush {}", name),
                )
            })?;

            let final_size = fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
            if final_size != expected {
                return Err(anyhow!(
                    "Download of {} is incomplete: {} of {} bytes",
                    name,
                    final_size,
                    expected
                ));
            }
        }

        // Complete by size is not the same as the right file. Resumed files
        // only streamed their tail, so each is read once here.
        for file in self.version.files() {
            model_integrity::verify_file(file, &self.model_dir.join(file.file)).await?;
        }

        self.progress.store(100, Ordering::Relaxed);
        report(total_bytes, started.elapsed().as_secs_f64());
        log::info!("GigaAM model download complete");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V3_FILES: &[Pinned] = model_integrity::GIGAAM;

    #[test]
    fn published_sizes_add_up_to_the_advertised_download() {
        assert_eq!(ModelVersion::V3.total_download_bytes(), 226_430_792);
        assert_eq!(ModelVersion::V4.total_download_bytes(), 255_300_839);
    }

    #[tokio::test]
    async fn an_empty_directory_reports_nothing_installed() {
        let temp = tempfile::tempdir().expect("temp dir");
        let engine =
            GigaamEngine::new_with_models_dir(Some(temp.path().to_path_buf())).expect("engine");

        let status = engine.status().await;
        assert!(!status.installed);
        assert!(!status.partial);
        assert!(!status.loaded);
        assert_eq!(status.progress, 0);
    }

    /// Checks the real endpoint: seeds a directory from an existing copy of the
    /// model, truncates one file and lets the downloader finish it with a range
    /// request. Opt-in because it needs the model on disk and network access:
    ///   GIGAAM_MODEL_DIR=<dir> cargo test --lib gigaam -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "needs GIGAAM_MODEL_DIR and network access"]
    async fn a_partial_file_is_resumed_from_the_published_source() {
        let source =
            std::path::PathBuf::from(std::env::var("GIGAAM_MODEL_DIR").expect("GIGAAM_MODEL_DIR"));
        let temp = tempfile::tempdir().expect("temp dir");
        let engine =
            GigaamEngine::new_with_models_dir(Some(temp.path().to_path_buf())).expect("engine");

        for &Pinned { file: name, .. } in V3_FILES {
            std::fs::copy(source.join(name), engine.model_dir().join(name)).expect("seed file");
        }

        // Cut the vocabulary short so only those few kilobytes are fetched again
        let vocab = engine.model_dir().join(V3_FILES[3].file);
        let content = std::fs::read(&vocab).expect("read vocab");
        std::fs::write(&vocab, &content[..5000]).expect("truncate vocab");

        assert!(engine.status().await.partial);
        engine.download_model(None).await.expect("resume download");

        let status = engine.status().await;
        assert!(status.installed, "download did not complete: {:?}", status);
        assert_eq!(std::fs::read(&vocab).expect("read vocab"), content);
    }

    /// The path the app actually takes: point the engine at a model directory,
    /// load it and transcribe. Opt-in, needs the model and a 16 kHz wav:
    ///   GIGAAM_MODEL_DIR=<dir> GIGAAM_TEST_WAV=<file.wav> \
    ///     cargo test --lib gigaam -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "needs GIGAAM_MODEL_DIR and GIGAAM_TEST_WAV"]
    async fn the_engine_loads_the_model_and_transcribes() {
        let source =
            std::path::PathBuf::from(std::env::var("GIGAAM_MODEL_DIR").expect("GIGAAM_MODEL_DIR"));
        let wav = std::env::var("GIGAAM_TEST_WAV").expect("GIGAAM_TEST_WAV");

        // The engine appends "gigaam" to the models directory, so seed it there
        let temp = tempfile::tempdir().expect("temp dir");
        let engine =
            GigaamEngine::new_with_models_dir(Some(temp.path().to_path_buf())).expect("engine");
        for &Pinned { file: name, .. } in V3_FILES {
            std::fs::copy(source.join(name), engine.model_dir().join(name)).expect("seed file");
        }

        assert!(engine.status().await.installed);
        engine.load_model().await.expect("load model");
        assert!(engine.is_model_loaded().await);
        assert_eq!(
            engine.get_current_model().await.as_deref(),
            Some(MODEL_NAME)
        );

        let (samples, sample_rate) =
            crate::diarization::dsp::read_wav(std::path::Path::new(&wav)).expect("read wav");
        assert_eq!(sample_rate, 16_000, "the test wav must be 16 kHz mono");

        let text = engine.transcribe_audio(samples).await.expect("transcribe");
        println!("engine text: {}", text);
        assert!(!text.trim().is_empty(), "expected some text");

        assert!(engine.unload_model().await);
        assert!(!engine.is_model_loaded().await);
    }

    /// Compare the app's CPU path with the formatted output of the pinned
    /// package's reference client on the same 16 kHz mono WAV.
    #[tokio::test]
    #[ignore = "needs GIGAAM_V4_MODEL_DIR, GIGAAM_V4_TEST_WAV, and GIGAAM_V4_EXPECTED"]
    async fn v4_matches_the_reference_client() {
        let source = PathBuf::from(std::env::var_os("GIGAAM_V4_MODEL_DIR").expect("model dir"));
        let wav = PathBuf::from(std::env::var_os("GIGAAM_V4_TEST_WAV").expect("wav"));
        let expected = std::env::var("GIGAAM_V4_EXPECTED").expect("expected text");
        assert!(!expected.trim().is_empty());

        let temp = tempfile::tempdir().expect("temp dir");
        let models = Some(temp.path().to_path_buf());
        let v3 = GigaamEngine::new_with_models_dir(models.clone()).expect("v3 engine");
        let v4 = GigaamEngine::for_version(models, ModelVersion::V4).expect("v4 engine");
        for file in ModelVersion::V4.files() {
            std::fs::copy(source.join(file.file), v4.model_dir().join(file.file))
                .expect("seed file");
        }
        assert!(!v3.status().await.installed);
        assert!(v4.status().await.installed);
        v4.load_model().await.expect("verify and load model");
        assert_eq!(v4.get_current_model().await.as_deref(), Some(V4_MODEL_NAME));

        let (samples, sample_rate) = crate::diarization::dsp::read_wav(&wav).expect("read WAV");
        assert_eq!(sample_rate, 16_000);
        let duration = samples.len() as f64 / f64::from(sample_rate);
        let started = Instant::now();
        let (text, words) = v4
            .transcribe_audio_with_words(samples)
            .await
            .expect("transcribe");
        println!(
            "GigaAM v4: {duration:.2}s of audio in {:.2}s",
            started.elapsed().as_secs_f64()
        );
        assert_eq!(text, expected);
        assert!(words.is_none());
        assert_eq!(v4.transcribe_audio(vec![0.0; 16_000]).await.unwrap(), "");
        assert_eq!(v4.transcribe_audio(vec![0.0; 100]).await.unwrap(), "");
        v4.delete_model().await.expect("delete v4");
        assert!(!v4.status().await.installed);
        assert!(v3.model_dir().is_dir());
    }

    #[tokio::test]
    #[ignore = "needs GIGAAM_V4_MODEL_DIR and network access"]
    async fn v4_download_resumes_the_encoder() {
        let source = PathBuf::from(std::env::var_os("GIGAAM_V4_MODEL_DIR").expect("model dir"));
        let temp = tempfile::tempdir().expect("temp dir");
        let engine = GigaamEngine::for_version(Some(temp.path().to_path_buf()), ModelVersion::V4)
            .expect("v4 engine");
        let encoder = ModelVersion::V4.files().first().unwrap();
        let partial_path = engine.model_dir().join(encoder.file);
        std::fs::copy(source.join(encoder.file), &partial_path).expect("seed encoder");
        std::fs::OpenOptions::new()
            .write(true)
            .open(partial_path)
            .unwrap()
            .set_len(encoder.size - 32_768)
            .unwrap();
        assert!(engine.status().await.partial);
        engine
            .download_model(None)
            .await
            .expect("resume v4 download");
        assert!(engine.status().await.installed);
    }

    #[tokio::test]
    async fn a_truncated_file_is_reported_as_partial() {
        let temp = tempfile::tempdir().expect("temp dir");
        let engine =
            GigaamEngine::new_with_models_dir(Some(temp.path().to_path_buf())).expect("engine");
        std::fs::write(engine.model_dir().join(V3_FILES[3].file), b"short").expect("write");

        let status = engine.status().await;
        assert!(!status.installed);
        assert!(status.partial);
        assert!(engine.load_model().await.is_err());
    }
}
