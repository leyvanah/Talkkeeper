// Retranscription module - allows re-processing stored audio with different settings

use crate::audio::decoder::decode_audio_file;
use crate::audio::vad::get_speech_chunks_with_thresholds_and_progress;
use super::common::{create_transcript_segments, split_segment_at_silence};
use super::constants::AUDIO_EXTENSIONS;
use super::own_speech::echo_spans;
use super::own_speech_record::read_timelines;
use super::word_timing::{shift, to_json, WordTiming};
use crate::database::repositories::transcript_edit::{outside_protected, NewLine, TranscriptEditsRepository, Track};
use super::working_track::{find_working_track, WORKING_SAMPLE_RATE};
use crate::config::{DEFAULT_WHISPER_MODEL, DEFAULT_PARAKEET_MODEL};
use crate::database::fields;
use crate::database::models::DateTimeUtc;
use crate::database::repositories::vocabulary::VocabularyRepository;
use crate::parakeet_engine::ParakeetEngine;
use crate::state::AppState;
use crate::whisper_engine::WhisperEngine;
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, Runtime};

/// Global flag to track if retranscription is in progress
static RETRANSCRIPTION_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Global flag to signal cancellation
static RETRANSCRIPTION_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Which meeting the running retranscription belongs to.
///
/// A window can be reloaded, or opened after the work began, and then nothing
/// on screen knows what is running: progress events are the only announcement,
/// and there are none while a long recording is being decoded. So the answer
/// has to be available on demand, not only as it happens.
static RETRANSCRIPTION_MEETING: Mutex<Option<String>> = Mutex::new(None);

/// RAII guard for RETRANSCRIPTION_IN_PROGRESS flag
/// Ensures flag is cleared even if retranscription panics or returns early
struct RetranscriptionGuard;

impl RetranscriptionGuard {
    /// Create guard and set flag atomically
    fn acquire(meeting_id: &str) -> Result<Self, String> {
        if RETRANSCRIPTION_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("Retranscription already in progress".to_string());
        }
        if let Ok(mut current) = RETRANSCRIPTION_MEETING.lock() {
            *current = Some(meeting_id.to_string());
        }
        Ok(RetranscriptionGuard)
    }
}

impl Drop for RetranscriptionGuard {
    fn drop(&mut self) {
        if let Ok(mut current) = RETRANSCRIPTION_MEETING.lock() {
            *current = None;
        }
        RETRANSCRIPTION_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// What the application is working on, for a window that has just opened.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionStatus {
    pub in_progress: bool,
    pub meeting_id: Option<String>,
}

/// VAD redemption time in milliseconds - bridges natural pauses in speech
/// Batch processing needs longer redemption (2000ms) than the live pipeline
/// because the entire file is processed at once and short redemption fragments
/// speech at every natural sentence/topic pause (500ms-2s)
const VAD_REDEMPTION_TIME_MS: u32 = 2000;

/// Progress update emitted during retranscription
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionProgress {
    pub meeting_id: String,
    pub stage: String, // "decoding", "transcribing", "saving"
    pub progress_percentage: u32,
    pub message: String,
}

/// Result of retranscription
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionResult {
    pub meeting_id: String,
    pub segments_count: usize,
    /// Lines a person corrected or wrote, left as they were.
    #[serde(default)]
    pub kept_count: usize,
    pub duration_seconds: f64,
    pub language: Option<String>,
}

/// Error during retranscription
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionError {
    pub meeting_id: String,
    pub error: String,
}

/// Check if retranscription is currently in progress
pub fn is_retranscription_in_progress() -> bool {
    RETRANSCRIPTION_IN_PROGRESS.load(Ordering::SeqCst)
}

/// Cancel ongoing retranscription
pub fn cancel_retranscription() {
    RETRANSCRIPTION_CANCELLED.store(true, Ordering::SeqCst);
}

/// Start retranscription of a meeting's audio
async fn start_retranscription<R: Runtime>(
    _guard: RetranscriptionGuard,
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    initial_prompt: Option<String>,
) -> Result<RetranscriptionResult> {
    let use_parakeet = provider.as_deref() == Some("parakeet");
    // The external service holds its own model - there is nothing local to unload
    let use_external = provider.as_deref() == Some("externalStt");
    let use_gigaam = provider.as_deref() == Some("gigaam");
    // Held for the whole job, except while it steps aside for a recording.
    let mut batch_lease = Some(super::common::acquire_stt_batch_lease().await);
    let result = run_retranscription(
        app.clone(),
        meeting_id.clone(),
        meeting_folder_path,
        language,
        model.clone(),
        provider,
        initial_prompt,
        &mut batch_lease,
    )
    .await;
    // Unload the engine after the batch job (success, failure, or cancellation)
    if use_gigaam {
        // A cancelled job can be returning from the wait for a recording, with
        // its lease released. Another batch may have taken the engine meanwhile.
        let _cleanup_guard = if batch_lease.is_none() {
            Some(super::common::acquire_engine_lifecycle_lock().await)
        } else {
            None
        };
        super::import::unload_gigaam_after_batch(model.as_deref()).await;
    } else if !use_external {
        super::common::unload_engine_after_batch(use_parakeet).await;
    }
    drop(batch_lease);

    // Guard will automatically clear flag on drop
    // No need for manual: RETRANSCRIPTION_IN_PROGRESS.store(false, Ordering::SeqCst);

    match &result {
        Ok(res) => {
            let _ = app.emit(
                "retranscription-complete",
                serde_json::json!({
                    "meeting_id": res.meeting_id,
                    "segments_count": res.segments_count,
                    "kept_count": res.kept_count,
                    "duration_seconds": res.duration_seconds,
                    "language": res.language
                }),
            );
        }
        Err(e) => {
            let _ = app.emit(
                "retranscription-error",
                RetranscriptionError {
                    meeting_id: meeting_id.clone(),
                    error: e.to_string(),
                },
            );
        }
    }

    result
}

/// Find audio file in meeting folder
/// Tries common names first, then scans for any file with an audio extension
pub(crate) fn find_audio_file(folder: &Path) -> Result<PathBuf> {
    let candidates = [
        "audio.mp4", "audio.m4a", "audio.wav", "audio.mp3",
        "audio.flac", "audio.ogg", "recording.mp4",
        "audio.mkv", "audio.webm", "audio.wma",
    ];

    for name in candidates {
        let path = folder.join(name);
        if path.exists() {
            return Ok(path);
        }
    }

    // Fallback: scan folder for any file with an audio extension
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(ext) = path.extension() {
                let ext = ext.to_string_lossy().to_lowercase();
                if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
                    return Ok(path);
                }
            }
        }
    }

    Err(anyhow!("No audio file found in: {}", folder.display()))
}

struct RetranscriptionSource {
    path: PathBuf,
    label: &'static str,
    speaker_hint: Option<&'static str>,
    positive_threshold: f32,
    negative_threshold: f32,
    /// Whether the detector record applies to this track.
    ///
    /// Only the working track qualifies. The record counts windows of it, one
    /// for one, so any other file — the delivery track, the mixed playback —
    /// would be judged against a clock that is only nearly the same as its
    /// own, and the failure mode there is deleting something the owner said.
    gated_by_the_record: bool,
}

fn find_retranscription_sources(folder: &Path, fallback: &Path) -> Vec<RetranscriptionSource> {
    // The recording kept the 16 kHz stream it was already producing for VAD.
    // Reading it is the same audio without the decode and the resampling —
    // on an hour-long session, minutes saved before the first word. Only a
    // complete pair is used, so a half-written one cannot silently truncate
    // the transcript; recordings made before this fall back to the delivery
    // tracks (see `super::working_track`).
    let (mic_path, system_path, from_working_tracks) = match (
        find_working_track(folder, "mic"),
        find_working_track(folder, "system"),
    ) {
        (Some(mic), Some(system)) => {
            info!("Retranscribing from the 16 kHz working tracks");
            (mic, system, true)
        }
        _ => (
            folder.join("mic.mp4"),
            folder.join("system.mp4"),
            false,
        ),
    };
    let mut sources = Vec::new();

    if mic_path.is_file() && system_path.is_file() {
        sources.push(RetranscriptionSource {
            path: mic_path,
            label: "microphone",
            speaker_hint: Some("You"),
            positive_threshold: 0.20,
            negative_threshold: 0.10,
            gated_by_the_record: from_working_tracks,
        });
        sources.push(RetranscriptionSource {
            path: system_path,
            label: "system audio",
            speaker_hint: Some("Guest"),
            positive_threshold: 0.50,
            negative_threshold: 0.35,
            gated_by_the_record: false,
        });
    }
    if sources.is_empty() {
        sources.push(RetranscriptionSource {
            path: fallback.to_path_buf(),
            label: "mixed audio",
            speaker_hint: None,
            positive_threshold: 0.50,
            negative_threshold: 0.35,
            gated_by_the_record: false,
        });
    }

    sources
}

/// Silence the stretches the detector said were nothing but the speakers.
///
/// Done to the audio, before voice detection, rather than to the segments
/// after it — and that is not a detail. This pass bridges pauses of two
/// seconds, so one segment routinely runs from the echo straight through the
/// answer he gave over it: dropping segments would either keep the echo or
/// take his answer with it. Silenced first, the stretch simply is not speech
/// any more, and the segments fall where they should.
///
/// Returns how much was silenced, which is worth a line in the log: it is
/// audio being erased from this pass on the strength of a stored answer.
pub(crate) fn silence_the_speakers(
    samples: &mut [f32],
    sample_rate: u32,
    own_speech: &crate::audio::own_speech::WindowTimeline,
    far_end: &crate::audio::own_speech::WindowTimeline,
) -> f64 {
    silence_spans(samples, sample_rate, &echo_spans(own_speech, far_end))
}

/// Silence the given stretches, wherever the answer came from.
pub(crate) fn silence_spans(samples: &mut [f32], sample_rate: u32, spans: &[(f64, f64)]) -> f64 {
    let mut silenced_ms = 0.0f64;
    for &(from_ms, to_ms) in spans {
        let first = ((from_ms / 1000.0) * sample_rate as f64).round() as usize;
        let last = (((to_ms / 1000.0) * sample_rate as f64).round() as usize).min(samples.len());
        if first >= last {
            continue;
        }
        samples[first..last].fill(0.0);
        silenced_ms += (last - first) as f64 / sample_rate as f64 * 1000.0;
    }
    silenced_ms
}

/// The loudness of the system track, window by window.
///
/// Read separately from the pass over the sources: the microphone is decoded
/// first and has to be judged before its voice detection runs, and holding
/// both hour-long tracks in memory at once to avoid one decode is not a trade
/// worth making.
async fn measure_the_far_end(
    sources: &[RetranscriptionSource],
) -> Option<crate::audio::echo_offline::Envelope> {
    let system = sources
        .iter()
        .find(|source| source.speaker_hint == Some("Guest"))?;
    let path = system.path.clone();
    let decoded = tokio::task::spawn_blocking(move || decode_audio_file(&path))
        .await
        .ok()?
        .ok()?;
    let samples = tokio::task::spawn_blocking(move || decoded.to_whisper_format())
        .await
        .ok()?;
    Some(crate::audio::echo_offline::Envelope::measure(
        &samples,
        WORKING_SAMPLE_RATE,
        crate::audio::echo_offline::WINDOW_MS,
    ))
}

fn create_source_labeled_segments(
    transcripts: &[(String, f64, f64)],
    speaker_hints: &[Option<&str>],
    recording_started_at: DateTime<Utc>,
) -> Result<Vec<crate::api::TranscriptSegment>> {
    debug_assert_eq!(transcripts.len(), speaker_hints.len());
    let mut segments = create_transcript_segments(transcripts, recording_started_at)?;
    for (segment, speaker_hint) in segments.iter_mut().zip(speaker_hints) {
        segment.speaker = speaker_hint.map(str::to_string);
    }
    Ok(segments)
}

/// Internal function to run retranscription
#[allow(clippy::too_many_arguments)]
async fn run_retranscription<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    initial_prompt: Option<String>,
    lease: &mut Option<super::common::SttBatchLease>,
) -> Result<RetranscriptionResult> {
    let folder_path = PathBuf::from(&meeting_folder_path);
    let audio_path = find_audio_file(&folder_path)?;
    let sources = find_retranscription_sources(&folder_path, &audio_path);

    // Determine which provider to use (default to whisper)
    let use_parakeet = provider.as_deref() == Some("parakeet");
    let use_external = provider.as_deref() == Some("externalStt");
    let use_gigaam = provider.as_deref() == Some("gigaam");

    info!(
        "Starting retranscription for meeting {} with language {:?}, model {:?}, provider {:?}",
        meeting_id, language, model, provider
    );

    let source_count = sources.len();
    let mut duration_seconds = 0.0f64;
    let mut speech_segments = Vec::new();

    // What the detector answered while this was being recorded, if it was on
    // and the recording closed cleanly. Absent for everything recorded before
    // this existed, and for everything recorded with Windows cancelling the
    // echo instead — which is the default.
    let own_speech_record = read_timelines(&folder_path);

    // Without that record, the echo is measured from the tracks themselves:
    // they came off one clock, and the speakers' return is the system track
    // again, quieter and a little later. Only the loudness of each window is
    // kept, so this costs one decode and a few hundred numbers a second.
    let system_envelope = if own_speech_record.is_none() {
        measure_the_far_end(&sources).await
    } else {
        None
    };

    // Retained source tracks prevent one speaker from masking the other. Older
    // recordings fall back to the mixed playback file.
    for (source_index, source) in sources.into_iter().enumerate() {
        if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
            return Err(anyhow!("Retranscription cancelled"));
        }
        // Finding speech is heavy too; it waits for a recording like the rest.
        step_aside_for_recording(&app, &meeting_id, lease, 5).await?;

        emit_progress(
            &app,
            &meeting_id,
            "decoding",
            (5.0 + (source_index as f32 / source_count as f32) * 20.0) as u32,
            &format!("Decoding {}...", source.label),
        );

        let path_for_decode = source.path.clone();
        let decoded = tokio::task::spawn_blocking(move || decode_audio_file(&path_for_decode))
            .await
            .map_err(|e| anyhow!("Decode task panicked: {}", e))??;
        duration_seconds = duration_seconds.max(decoded.duration_seconds);
        info!(
            "Decoded {}: {:.2}s, {}Hz, {} channels",
            source.label, decoded.duration_seconds, decoded.sample_rate, decoded.channels
        );

        let mut audio_samples = tokio::task::spawn_blocking(move || decoded.to_whisper_format())
            .await
            .map_err(|e| anyhow!("Resample task panicked: {}", e))?;

        // Before voice detection, take out what the detector said was only the
        // speakers coming back. Without this the pass would hand the owner's
        // channel words the other person said — which is what it used to do.
        let is_microphone = source.speaker_hint == Some("You");
        if is_microphone {
            match (own_speech_record.as_ref(), system_envelope.as_ref()) {
                // What the detector answered while it was recorded.
                (Some((own_speech, far_end)), _) if source.gated_by_the_record => {
                    let silenced = silence_the_speakers(
                        &mut audio_samples,
                        WORKING_SAMPLE_RATE,
                        own_speech,
                        far_end,
                    );
                    if silenced > 0.0 {
                        info!(
                            "🔇 Silenced {:.1}s of the microphone track the speakers had played under alone",
                            silenced / 1000.0
                        );
                    }
                }
                // Nobody judged this recording while it ran: measure it now.
                (None, Some(system)) => {
                    let mic = crate::audio::echo_offline::Envelope::measure(
                        &audio_samples,
                        WORKING_SAMPLE_RATE,
                        crate::audio::echo_offline::WINDOW_MS,
                    );
                    let measured = crate::audio::echo_offline::measure(&mic, system);
                    info!(
                        "🔇 Echo measured from the tracks: {}",
                        crate::audio::echo_offline::describe(&measured)
                    );
                    if !measured.spans.is_empty() {
                        let silenced =
                            silence_spans(&mut audio_samples, WORKING_SAMPLE_RATE, &measured.spans);
                        info!(
                            "🔇 Silenced {:.1}s of the microphone the speakers had played under",
                            silenced / 1000.0
                        );
                    }
                }
                _ => info!(
                    "No own-speech record for this recording: reading the microphone as it was stored"
                ),
            }
        }

        let app_for_vad = app.clone();
        let meeting_id_for_vad = meeting_id.clone();
        let source_label = source.label;
        let speaker_hint = source.speaker_hint;
        let positive_threshold = source.positive_threshold;
        let negative_threshold = source.negative_threshold;
        let source_progress_span = 20.0 / source_count as f32;
        let source_progress_start = 5.0
            + source_index as f32 * source_progress_span
            + source_progress_span / 2.0;
        let vad_progress_span = source_progress_span / 2.0;

        let mut source_segments = tokio::task::spawn_blocking(move || {
            get_speech_chunks_with_thresholds_and_progress(
                &audio_samples,
                VAD_REDEMPTION_TIME_MS,
                positive_threshold,
                negative_threshold,
                |vad_progress, segments_found| {
                    emit_progress(
                        &app_for_vad,
                        &meeting_id_for_vad,
                        "vad",
                        (source_progress_start
                            + vad_progress_span * vad_progress as f32 / 100.0)
                            as u32,
                        &format!(
                            "Detecting {} speech... {}% ({} found)",
                            source_label, vad_progress, segments_found
                        ),
                    );
                    !RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst)
                },
            )
        })
        .await
        .map_err(|e| anyhow!("VAD task panicked: {}", e))?
        .map_err(|e| anyhow!("VAD processing failed for {}: {}", source_label, e))?;

        info!("VAD detected {} {} segments", source_segments.len(), source_label);
        speech_segments.extend(
            source_segments
                .drain(..)
                .map(|segment| (segment, speaker_hint)),
        );
    }

    speech_segments.sort_by(|a, b| {
        a.0.start_timestamp_ms
            .partial_cmp(&b.0.start_timestamp_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let total_segments = speech_segments.len();
    info!("VAD detected {} speech segments (redemption_time={}ms)", total_segments, VAD_REDEMPTION_TIME_MS);

    // Diagnostic: log segment duration distribution
    if !speech_segments.is_empty() {
        let durations_ms: Vec<f64> = speech_segments.iter()
            .map(|(s, _)| s.end_timestamp_ms - s.start_timestamp_ms)
            .collect();
        let total_speech_ms: f64 = durations_ms.iter().sum();
        let avg_duration = total_speech_ms / durations_ms.len() as f64;
        let min_duration = durations_ms.iter().cloned().fold(f64::INFINITY, f64::min);
        let max_duration = durations_ms.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        info!(
            "VAD segment stats: avg={:.0}ms, min={:.0}ms, max={:.0}ms, total_speech={:.1}s/{:.1}s ({:.0}%)",
            avg_duration, min_duration, max_duration,
            total_speech_ms / 1000.0, duration_seconds,
            (total_speech_ms / 1000.0 / duration_seconds) * 100.0
        );
        // Log first 10 segments for detailed inspection
        for (i, (seg, speaker_hint)) in speech_segments.iter().take(10).enumerate() {
            let dur = seg.end_timestamp_ms - seg.start_timestamp_ms;
            debug!("  Segment {}: {:.0}ms-{:.0}ms ({:.0}ms, {} samples, {:?})",
                i, seg.start_timestamp_ms, seg.end_timestamp_ms, dur, seg.samples.len(), speaker_hint);
        }
        if total_segments > 10 {
            debug!("  ... and {} more segments", total_segments - 10);
        }
    }

    if total_segments == 0 {
        warn!("No speech detected in audio");
        return Err(anyhow!("No speech detected in audio file"));
    }

    emit_progress(&app, &meeting_id, "transcribing", 25, "Loading transcription engine...");

    // Initialize the appropriate engine once (not per-segment)
    let mut whisper_engine = if !use_parakeet && !use_external && !use_gigaam {
        Some(get_or_init_whisper(&app, model.as_deref()).await?)
    } else {
        None
    };
    let mut parakeet_engine = if use_parakeet {
        Some(get_or_init_parakeet(&app, model.as_deref()).await?)
    } else {
        None
    };
    let external_stt = if use_external {
        Some(get_or_init_external_stt(&app).await?)
    } else {
        None
    };
    let mut gigaam_engine = if use_gigaam {
        Some(super::import::get_or_init_gigaam(model.as_deref()).await?)
    } else {
        None
    };

    // Split very long segments at silence boundaries for better transcription quality.
    // Hard cuts at arbitrary sample positions lose words at boundaries. Instead, scan
    // for the lowest-energy window near the target split point and cut there.
    const MAX_SEGMENT_SAMPLES: usize = 25 * 16000; // 25 seconds at 16kHz

    let mut processable_segments: Vec<(crate::audio::vad::SpeechSegment, Option<&'static str>)> = Vec::new();
    for (segment, speaker_hint) in &speech_segments {
        if segment.samples.len() > MAX_SEGMENT_SAMPLES {
            debug!(
                "Splitting large segment ({:.0}ms, {} samples) at silence boundaries",
                segment.end_timestamp_ms - segment.start_timestamp_ms,
                segment.samples.len()
            );

            let sub_segments = split_segment_at_silence(segment, MAX_SEGMENT_SAMPLES);
            debug!("Split into {} sub-segments", sub_segments.len());
            processable_segments.extend(
                sub_segments
                    .into_iter()
                    .map(|segment| (segment, *speaker_hint)),
            );
        } else {
            processable_segments.push((segment.clone(), *speaker_hint));
        }
    }

    let processable_count = processable_segments.len();
    info!("Processing {} segments (after splitting)", processable_count);

    // Process each speech segment with progress updates
    let mut all_transcripts: Vec<(String, f64, f64)> = Vec::new(); // (text, start_ms, end_ms)
    let mut speaker_hints: Vec<Option<&'static str>> = Vec::new();
    // When each word was said, on the recording's clock, alongside each text.
    let mut all_words: Vec<Option<Vec<WordTiming>>> = Vec::new();
    let mut total_confidence = 0.0f32;

    for (i, (segment, speaker_hint)) in processable_segments.iter().enumerate() {
        // Check for cancellation before each segment
        if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
            return Err(anyhow!("Retranscription cancelled"));
        }

        // Calculate progress (25% to 80% range for transcription)
        let progress = 25 + ((i as f32 / processable_count as f32) * 55.0) as u32;

        // A recording started meanwhile has the machine first. The model may
        // have been let go while the job waited, so it is asked for again.
        if step_aside_for_recording(&app, &meeting_id, lease, progress).await? {
            if let Some(engine) = whisper_engine.as_mut() {
                *engine = get_or_init_whisper(&app, model.as_deref()).await?;
            }
            if let Some(engine) = parakeet_engine.as_mut() {
                *engine = get_or_init_parakeet(&app, model.as_deref()).await?;
            }
            if let Some(engine) = gigaam_engine.as_mut() {
                *engine = super::import::get_or_init_gigaam(model.as_deref()).await?;
            }
        }
        let segment_duration_sec = (segment.end_timestamp_ms - segment.start_timestamp_ms) / 1000.0;
        emit_progress(
            &app,
            &meeting_id,
            "transcribing",
            progress,
            &format!(
                "Transcribing segment {} of {} ({:.1}s)...",
                i + 1,
                processable_count,
                segment_duration_sec
            ),
        );

        // Skip very short segments (< 100ms of audio = 1600 samples at 16kHz)
        if segment.samples.len() < 1600 {
            debug!("Skipping short segment {} with {} samples", i, segment.samples.len());
            continue;
        }

        // Transcribe this segment
        let (text, conf, words) = if use_gigaam {
            let engine = gigaam_engine.as_ref().unwrap();
            let (text, words) = engine
                .transcribe_audio_with_words(segment.samples.clone())
                .await
                .map_err(|e| anyhow!("GigaAM transcription failed on segment {}: {}", i, e))?;
            // Greedy transducer decoding reports no confidence
            (text, 0.9f32, words)
        } else if use_external {
            let provider = external_stt.as_ref().unwrap();
            let wav = crate::audio::transcription::external_stt::encode_wav_pcm16(
                &segment.samples,
                16000,
            );
            let text = provider
                .transcribe_wav(wav, language.as_deref())
                .await
                .map_err(|e| {
                    anyhow!("External STT transcription failed on segment {}: {}", i, e)
                })?;
            // The service reports no confidence; use the same placeholder as Parakeet
            (text, 0.9f32, None)
        } else if use_parakeet {
            let engine = parakeet_engine.as_ref().unwrap();
            let text = engine
                .transcribe_audio(segment.samples.clone())
                .await
                .map_err(|e| anyhow!("Parakeet transcription failed on segment {}: {}", i, e))?;
            (text, 0.9f32, None)
        } else {
            let engine = whisper_engine.as_ref().unwrap();
            let (text, conf, _, words) = engine
                .transcribe_audio_with_words(
                    segment.samples.clone(),
                    language.clone(),
                    initial_prompt.as_deref(),
                )
                .await
                .map_err(|e| anyhow!("Whisper transcription failed on segment {}: {}", i, e))?;
            (text, conf, words)
        };

        // Skip empty transcripts
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            debug!(
                "Segment {}/{}: {:.1}s, conf={:.2}, {} chars",
                i + 1, processable_count, segment_duration_sec, conf, trimmed.chars().count()
            );
            all_transcripts.push((text, segment.start_timestamp_ms, segment.end_timestamp_ms));
            speaker_hints.push(*speaker_hint);
            all_words.push(words.map(|mut words| {
                shift(&mut words, segment.start_timestamp_ms / 1000.0);
                words
            }));
            total_confidence += conf;
        } else {
            debug!("Segment {}/{}: {:.1}s — empty transcription", i + 1, processable_count, segment_duration_sec);
        }
    }

    let transcribed_count = all_transcripts.len();
    let avg_confidence = if transcribed_count > 0 {
        total_confidence / transcribed_count as f32
    } else {
        0.0
    };

    info!(
        "Transcription complete: {} segments transcribed out of {}, avg confidence: {:.2}",
        transcribed_count, processable_count, avg_confidence
    );

    // Check for cancellation
    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(anyhow!("Retranscription cancelled"));
    }

    emit_progress(&app, &meeting_id, "saving", 80, "Saving transcripts...");

    // Save to database
    let app_state = app
        .try_state::<AppState>()
        .ok_or_else(|| anyhow!("App state not available"))?;

    // Wrap delete+insert+update in a transaction to prevent data loss
    let pool = app_state.db_manager.pool();
    let stored_recording_start: DateTimeUtc =
        sqlx::query_scalar("SELECT created_at FROM meetings WHERE id = ?")
            .bind(&meeting_id)
            .fetch_one(pool)
            .await
            .map_err(|e| anyhow!("Failed to load meeting recording start: {}", e))?;
    let recording_started_at = crate::api::recording_started_at_from_folder(&meeting_folder_path)
        .unwrap_or(stored_recording_start.0);

    // A person's corrections outrank the recognizer: nothing is written over a
    // line someone edited or removed, on the track it belongs to.
    let protected = {
        let mut read = pool
            .begin()
            .await
            .map_err(|e| anyhow!("Failed to read corrections: {}", e))?;
        let spans = TranscriptEditsRepository::protected_spans(&mut read, &meeting_id)
            .await
            .map_err(|e| anyhow!("Failed to read corrections: {}", e))?;
        read.commit()
            .await
            .map_err(|e| anyhow!("Failed to read corrections: {}", e))?;
        spans
    };
    let tracks_known = speaker_hints.iter().any(|hint| hint.is_some());
    if !protected.is_empty() {
        let recognized = all_transcripts.len();
        let mut texts = Vec::new();
        let mut hints = Vec::new();
        let mut timings = Vec::new();
        for (((text, start_ms, end_ms), hint), words) in all_transcripts
            .drain(..)
            .zip(speaker_hints.drain(..))
            .zip(all_words.drain(..))
        {
            let track = match hint {
                Some("You") => Track::Mic,
                Some(_) => Track::System,
                None => Track::Any,
            };
            let line = NewLine {
                text,
                start: start_ms / 1000.0,
                end: end_ms / 1000.0,
                track,
                words,
            };
            for kept in outside_protected(line, &protected) {
                texts.push((kept.text, kept.start * 1000.0, kept.end * 1000.0));
                hints.push(hint);
                timings.push(kept.words);
            }
        }
        info!(
            "Kept clear of {} corrected stretches: {} of {} recognized lines written",
            protected.len(),
            texts.len(),
            recognized
        );
        all_transcripts = texts;
        speaker_hints = hints;
        all_words = timings;
    }

    // Reconstructed timestamps must remain stable across repeated runs.
    let mut segments =
        create_source_labeled_segments(&all_transcripts, &speaker_hints, recording_started_at)?;
    // Each line was recognised from one track, and its label says which — read
    // before a carried name takes the label's place.
    let tracks: Vec<Option<&'static str>> = segments
        .iter()
        .map(|segment| crate::diarization::by_device::source_of_label(segment.speaker.as_deref()))
        .collect();

    let mut conn = pool.acquire().await.map_err(|e| anyhow!("DB error: {}", e))?;
    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(|e| anyhow!("Failed to start transaction: {}", e))?;

    if recording_started_at != stored_recording_start.0 {
        sqlx::query("UPDATE meetings SET created_at = ? WHERE id = ?")
            .bind(recording_started_at)
            .bind(&meeting_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| anyhow!("Failed to repair meeting recording start: {}", e))?;
    }

    // Names a person gave speakers go back onto the new lines where they sat
    // in the recording, before the old lines are gone.
    let named = crate::diarization::carried_names::named_spans(&mut tx, &meeting_id)
        .await
        .map_err(|e| anyhow!("Failed to read speaker names: {}", e))?;
    if !named.is_empty() {
        let mut carried = 0usize;
        for (segment, track) in segments.iter_mut().zip(&tracks) {
            let (Some(start), Some(end)) = (segment.audio_start_time, segment.audio_end_time) else {
                continue;
            };
            if let Some(name) = crate::diarization::carried_names::name_for(start, end, *track, &named) {
                segment.speaker = Some(name);
                carried += 1;
            }
        }
        info!("Carried speaker names onto {} of {} new lines", carried, segments.len());
    }

    // The recognizer's old lines go; the lines a person wrote stay.
    let kept_count = TranscriptEditsRepository::clear_machine_lines(&mut tx, &meeting_id, tracks_known)
        .await
        .map_err(|e| anyhow!("Failed to delete existing transcripts: {}", e))?;

    let with_words = all_words.iter().filter(|words| words.is_some()).count();
    info!(
        "Word timings kept for {} of {} transcript lines",
        with_words,
        segments.len()
    );
    // Segments are made from the texts one for one and in order, so the
    // timings line up with them by position.
    for ((segment, words), track) in segments.iter().zip(all_words.iter()).zip(&tracks) {
        sqlx::query(
            "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, duration, speaker, words, source_track)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(&segment.id)
        .bind(&meeting_id)
        .bind(fields::seal(fields::TRANSCRIPT_TEXT, &segment.text)?)
        .bind(&segment.timestamp)
        .bind(segment.audio_start_time)
        .bind(segment.audio_end_time)
        .bind(segment.duration)
        .bind(fields::seal_joinable_opt(
            fields::TRANSCRIPT_SPEAKER,
            segment.speaker.as_deref(),
        )?)
        .bind(
            words
                .as_deref()
                .map(|words| fields::seal(fields::TRANSCRIPT_WORDS, &to_json(words)))
                .transpose()?,
        )
        .bind(*track)
        .execute(&mut *tx)
        .await
        .map_err(|e| anyhow!("Failed to insert transcript: {}", e))?;
    }

    // A person stays linked to a name that came back; other links go.
    crate::database::repositories::person::retain_present_speaker_mappings(&mut tx, &meeting_id)
        .await
        .map_err(|e| anyhow!("Failed to update person speaker mappings: {}", e))?;

    tx.commit().await
        .map_err(|e| anyhow!("Failed to commit transaction: {}", e))?;

    info!(
        "Updated {} transcripts for meeting {} in transaction",
        segments.len(),
        meeting_id
    );

    // The transcript has just replaced the rows in the database; nothing beside
    // the audio needs a second copy of it.
    emit_progress(&app, &meeting_id, "saving", 90, "Writing meeting details...");

    // Find audio filename for metadata
    let audio_filename = audio_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.mp4")
        .to_string();

    if let Err(e) = write_retranscription_metadata(
        &folder_path,
        &meeting_id,
        duration_seconds,
        &audio_filename,
    ) {
        warn!("Failed to update metadata.json: {}", e);
    }

    emit_progress(&app, &meeting_id, "complete", 100, "Retranscription complete");

    Ok(RetranscriptionResult {
        meeting_id,
        segments_count: segments.len(),
        kept_count,
        duration_seconds,
        language,
    })
}

/// A recording comes first. While one is on, the job waits between segments
/// and lets go of the engine, so the recording is neither slowed down by it
/// nor made to wait for it when it stops; it picks up where it was once the
/// recording ends. Returns whether it waited.
async fn step_aside_for_recording<R: Runtime>(
    app: &AppHandle<R>,
    meeting_id: &str,
    lease: &mut Option<super::common::SttBatchLease>,
    progress: u32,
) -> Result<bool> {
    if !crate::audio::recording_commands::is_recording_active() {
        return Ok(false);
    }
    info!("Retranscription paused while a recording is on");
    *lease = None;
    let mut waited_secs: u64 = 0;
    while crate::audio::recording_commands::is_recording_active() {
        if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
            return Err(anyhow!("Retranscription cancelled"));
        }
        // Said again now and then: the window takes a job it has not heard
        // from for minutes for a stalled one, and a recording lasts longer.
        if waited_secs % 30 == 0 {
            emit_progress(app, meeting_id, "paused", progress, "Paused while recording");
        }
        // Waiting is not idleness: the idle unloader must leave the model be.
        super::common::mark_stt_activity();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        waited_secs += 1;
    }
    *lease = Some(super::common::acquire_stt_batch_lease().await);
    info!("Retranscription resumed after the recording");
    emit_progress(app, meeting_id, "transcribing", progress, "Resuming...");
    Ok(true)
}

/// Emit progress event
fn emit_progress<R: Runtime>(
    app: &AppHandle<R>,
    meeting_id: &str,
    stage: &str,
    progress: u32,
    message: &str,
) {
    let _ = app.emit(
        "retranscription-progress",
        RetranscriptionProgress {
            meeting_id: meeting_id.to_string(),
            stage: stage.to_string(),
            progress_percentage: progress,
            message: message.to_string(),
        },
    );
}

/// Get or initialize the Whisper engine, auto-loading the model if needed
/// If `requested_model` is provided, ensures that specific model is loaded
async fn get_or_init_whisper<R: Runtime>(
    app: &AppHandle<R>,
    requested_model: Option<&str>,
) -> Result<Arc<WhisperEngine>> {
    use crate::whisper_engine::commands::WHISPER_ENGINE;

    let engine = {
        let guard = WHISPER_ENGINE.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().cloned()
    };

    match engine {
        Some(e) => {
            // Determine which model to use
            let target_model = match requested_model {
                Some(model) => model.to_string(),
                None => get_configured_whisper_model(app).await?,
            };

            // Check if the correct model is already loaded
            let current_model = e.get_current_model().await;
            let needs_load = match &current_model {
                Some(loaded) => loaded != &target_model,
                None => true,
            };

            if needs_load {
                info!(
                    "Loading Whisper model '{}' (current: {:?})",
                    target_model, current_model
                );

                // Discover available models first (populates the internal cache)
                info!("Discovering available Whisper models...");
                if let Err(discover_err) = e.discover_models().await {
                    warn!("Error during model discovery (continuing anyway): {}", discover_err);
                }

                match e.load_model(&target_model).await {
                    Ok(_) => {
                        info!("Whisper model '{}' loaded successfully", target_model);
                        Ok(e)
                    }
                    Err(load_err) => {
                        error!("Failed to load Whisper model '{}': {}", target_model, load_err);
                        Err(anyhow!("Failed to load Whisper model '{}': {}", target_model, load_err))
                    }
                }
            } else {
                info!("Whisper model '{}' already loaded", target_model);
                Ok(e)
            }
        }
        None => Err(anyhow!("Whisper engine not initialized")),
    }
}

/// Get the configured Whisper model name from the database
async fn get_configured_whisper_model<R: Runtime>(app: &AppHandle<R>) -> Result<String> {
    debug!("Getting configured Whisper model from database...");

    let app_state = app
        .try_state::<AppState>()
        .ok_or_else(|| {
            error!("App state not available");
            anyhow!("App state not available")
        })?;

    debug!("Querying transcript_settings table...");

    // Query the transcript settings from the database - get both provider and model
    let result: Option<(String, String)> = sqlx::query_as(
        "SELECT provider, model FROM transcript_settings WHERE id = '1'"
    )
    .fetch_optional(app_state.db_manager.pool())
    .await
    .map_err(|e| {
        error!("Failed to query transcript config: {}", e);
        anyhow!("Failed to query transcript config: {}", e)
    })?;

    match result {
        Some((provider, model)) => {
            info!("Found transcript config: provider={}, model={}", provider, model);

            // Check if provider is Whisper-based
            if provider == "localWhisper" || provider == "whisper" {
                Ok(model)
            } else {
                error!("Retranscription requires Whisper provider, but configured provider is: {}", provider);
                Err(anyhow!("Retranscription requires Whisper. Current provider '{}' does not support retranscription with language selection.", provider))
            }
        },
        None => {
            // Default to configured Whisper model if no config exists
            warn!("No transcript config found, using default model '{}'", DEFAULT_WHISPER_MODEL);
            Ok(DEFAULT_WHISPER_MODEL.to_string())
        }
    }
}

/// Build the external HTTP STT provider from the saved settings
async fn get_or_init_external_stt<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<Arc<crate::audio::transcription::external_stt::ExternalSttProvider>> {
    let app_state = app
        .try_state::<AppState>()
        .ok_or_else(|| anyhow!("App state not available"))?;

    let config = crate::api::api::load_external_stt_config(app_state.db_manager.pool())
        .await
        .map_err(|e| anyhow!(e))?;

    let provider = crate::audio::transcription::external_stt::ExternalSttProvider::new(config)
        .map_err(|e| anyhow!("External speech service is not configured: {}", e))?;

    info!(
        "Using external STT service at {} for retranscription",
        provider.config().display_name()
    );

    Ok(Arc::new(provider))
}

/// Get or initialize the Parakeet engine, auto-loading the model if needed
async fn get_or_init_parakeet<R: Runtime>(
    app: &AppHandle<R>,
    requested_model: Option<&str>,
) -> Result<Arc<ParakeetEngine>> {
    use crate::parakeet_engine::commands::PARAKEET_ENGINE;

    let engine = {
        let guard = PARAKEET_ENGINE.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().cloned()
    };

    match engine {
        Some(e) => {
            // Determine which model to use
            let target_model = match requested_model {
                Some(model) => model.to_string(),
                None => get_configured_parakeet_model(app).await?,
            };

            // Check if the correct model is already loaded
            let current_model = e.get_current_model().await;
            let needs_load = match &current_model {
                Some(loaded) => loaded != &target_model,
                None => true,
            };

            if needs_load {
                info!(
                    "Loading Parakeet model '{}' (current: {:?})",
                    target_model, current_model
                );

                // Discover available models first
                info!("Discovering available Parakeet models...");
                if let Err(discover_err) = e.discover_models().await {
                    warn!("Error during Parakeet model discovery (continuing anyway): {}", discover_err);
                }

                match e.load_model(&target_model).await {
                    Ok(_) => {
                        info!("Parakeet model '{}' loaded successfully", target_model);
                        Ok(e)
                    }
                    Err(load_err) => {
                        error!("Failed to load Parakeet model '{}': {}", target_model, load_err);
                        Err(anyhow!("Failed to load Parakeet model '{}': {}", target_model, load_err))
                    }
                }
            } else {
                info!("Parakeet model '{}' already loaded", target_model);
                Ok(e)
            }
        }
        None => Err(anyhow!("Parakeet engine not initialized")),
    }
}

/// Get the configured Parakeet model name from the database
async fn get_configured_parakeet_model<R: Runtime>(app: &AppHandle<R>) -> Result<String> {
    debug!("Getting configured Parakeet model from database...");

    let app_state = app
        .try_state::<AppState>()
        .ok_or_else(|| {
            error!("App state not available");
            anyhow!("App state not available")
        })?;

    // Query the transcript settings from the database
    let result: Option<(String, String)> = sqlx::query_as(
        "SELECT provider, model FROM transcript_settings WHERE id = '1'"
    )
    .fetch_optional(app_state.db_manager.pool())
    .await
    .map_err(|e| {
        error!("Failed to query transcript config: {}", e);
        anyhow!("Failed to query transcript config: {}", e)
    })?;

    match result {
        Some((provider, model)) => {
            info!("Found transcript config: provider={}, model={}", provider, model);

            if provider == "parakeet" {
                Ok(model)
            } else {
                // Default to configured Parakeet model
                warn!("Configured provider is not Parakeet, using default model");
                Ok(DEFAULT_PARAKEET_MODEL.to_string())
            }
        },
        None => {
            // Default to configured Parakeet model if no config exists
            warn!("No transcript config found, using default Parakeet model");
            Ok(DEFAULT_PARAKEET_MODEL.to_string())
        }
    }
}

/// Write or update metadata.json for retranscription (preserves existing fields, adds retranscribed_at)
fn write_retranscription_metadata(
    folder: &Path,
    meeting_id: &str,
    duration_seconds: f64,
    audio_filename: &str,
) -> Result<()> {
    let metadata_path = folder.join("metadata.json");
    let temp_path = folder.join(".metadata.json.tmp");
    let now = chrono::Utc::now().to_rfc3339();

    // Try to read existing metadata and update it
    let json = if metadata_path.exists() {
        let existing = std::fs::read_to_string(&metadata_path)?;
        let mut value: serde_json::Value = serde_json::from_str(&existing)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("retranscribed_at".to_string(), serde_json::json!(now));
            obj.insert("status".to_string(), serde_json::json!("completed"));
            obj.remove("detected_summary_language");
        }
        value
    } else {
        serde_json::json!({
            "version": "1.0",
            "meeting_id": meeting_id,
            "created_at": now,
            "completed_at": now,
            "retranscribed_at": now,
            "duration_seconds": duration_seconds,
            "audio_file": audio_filename,
            "status": "completed",
            "source": "retranscription"
        })
    };

    let json_string = serde_json::to_string_pretty(&json)?;
    std::fs::write(&temp_path, &json_string)?;
    std::fs::rename(&temp_path, &metadata_path)?;

    info!("Wrote metadata.json to {}", metadata_path.display());
    Ok(())
}

// Tauri commands

/// Response when retranscription is started
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionStarted {
    pub meeting_id: String,
    pub message: String,
}

// Start retranscription (Beta gated using configContext.betaFeatures)
#[tauri::command]
pub async fn start_retranscription_command<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    vocabulary_terms: Option<String>,
    vocabulary_scope: Option<String>,
) -> Result<RetranscriptionStarted, String> {

    // Reserve before returning so duplicate requests and cancellation also see
    // jobs queued behind an offline diarization pass.
    let guard = RetranscriptionGuard::acquire(&meeting_id)?;
    RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);

    let use_parakeet = provider.as_deref() == Some("parakeet");
    let initial_prompt = if use_parakeet {
        if vocabulary_terms
            .as_deref()
            .is_some_and(|terms| !terms.trim().is_empty())
        {
            return Err("Vocabulary hints are only supported by Whisper".to_string());
        }
        None
    } else {
        let state = app
            .try_state::<AppState>()
            .ok_or_else(|| "Database not initialized".to_string())?;
        let pool = state.db_manager.pool();
        if let Some(terms) = vocabulary_terms
            .as_deref()
            .filter(|terms| !terms.trim().is_empty())
        {
            match vocabulary_scope.as_deref().unwrap_or("meeting") {
                "meeting" => {
                    VocabularyRepository::add_meeting(pool, &meeting_id, terms).await?;
                }
                "global" => {
                    VocabularyRepository::add_global(pool, terms).await?;
                }
                _ => return Err("Invalid vocabulary scope".to_string()),
            }
        }
        VocabularyRepository::get_effective(pool, Some(&meeting_id))
            .await
            .map_err(|error| error.to_string())?
    };

    // Clone values for the spawned task
    let meeting_id_clone = meeting_id.clone();

    // Spawn the retranscription in a background task
    tauri::async_runtime::spawn(async move {
        let _busy = crate::security::session::busy();
        let _operation_guard = crate::diarization::operation_guard().await;
        let result = start_retranscription(
            guard,
            app,
            meeting_id_clone,
            meeting_folder_path,
            language,
            model,
            provider,
            initial_prompt,
        )
        .await;

        // Errors are already emitted as events in start_retranscription
        // so we just log here for debugging
        if let Err(e) = result {
            error!("Retranscription failed: {}", e);
        }
    });

    Ok(RetranscriptionStarted {
        meeting_id,
        message: "Retranscription started".to_string(),
    })
}

#[tauri::command]
pub async fn cancel_retranscription_command() -> Result<(), String> {
    if !is_retranscription_in_progress() {
        return Err("No retranscription in progress".to_string());
    }
    cancel_retranscription();
    Ok(())
}

#[tauri::command]
pub async fn is_retranscription_in_progress_command() -> bool {
    is_retranscription_in_progress()
}

/// What is being retranscribed, if anything - so a window that opens mid-job
/// can show it and offer to stop it.
#[tauri::command]
pub async fn retranscription_status_command() -> RetranscriptionStatus {
    RetranscriptionStatus {
        in_progress: is_retranscription_in_progress(),
        meeting_id: RETRANSCRIPTION_MEETING.lock().ok().and_then(|id| id.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_recording_start() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-08-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    /// One second of 50 ms windows, as the detector record hands them back.
    fn timelines_of(
        windows: &[(Option<bool>, Option<bool>)],
    ) -> (
        crate::audio::own_speech::WindowTimeline,
        crate::audio::own_speech::WindowTimeline,
    ) {
        use crate::audio::own_speech::WindowTimeline;
        (
            WindowTimeline::from_slots(50.0, windows.iter().map(|(own, _)| *own).collect()),
            WindowTimeline::from_slots(50.0, windows.iter().map(|(_, far)| *far).collect()),
        )
    }

    #[test]
    fn the_speakers_are_silenced_and_nothing_else_is() {
        // Half a second of the speakers alone, then half a second of him.
        let mut windows = vec![(Some(false), Some(true)); 10];
        windows.extend(vec![(Some(true), Some(true)); 10]);
        let (own, far) = timelines_of(&windows);

        let mut samples = vec![1.0f32; WORKING_SAMPLE_RATE as usize];
        let silenced = silence_the_speakers(&mut samples, WORKING_SAMPLE_RATE, &own, &far);

        assert_eq!(silenced, 500.0);
        let half = WORKING_SAMPLE_RATE as usize / 2;
        assert!(samples[..half].iter().all(|sample| *sample == 0.0));
        assert!(samples[half..].iter().all(|sample| *sample == 1.0));
    }

    /// A recording made with the detector off, or before it existed, reaches
    /// this with nothing to say — and the audio has to come through untouched.
    #[test]
    fn an_unanswered_record_silences_nothing() {
        let (own, far) = timelines_of(&[(None, Some(true)); 20]);
        let mut samples = vec![1.0f32; WORKING_SAMPLE_RATE as usize];
        let silenced = silence_the_speakers(&mut samples, WORKING_SAMPLE_RATE, &own, &far);

        assert_eq!(silenced, 0.0);
        assert!(samples.iter().all(|sample| *sample == 1.0));
    }

    /// The record describes the whole recording; a track that was cut short
    /// must not send the silencing past the end of what it holds.
    #[test]
    fn a_record_longer_than_the_track_stops_at_the_end_of_it() {
        let (own, far) = timelines_of(&[(Some(false), Some(true)); 40]);
        let mut samples = vec![1.0f32; WORKING_SAMPLE_RATE as usize / 2];
        let silenced = silence_the_speakers(&mut samples, WORKING_SAMPLE_RATE, &own, &far);

        assert_eq!(silenced, 500.0);
        assert!(samples.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn test_create_transcript_segments_empty() {
        let transcripts: Vec<(String, f64, f64)> = vec![];
        let segments = create_transcript_segments(&transcripts, test_recording_start()).unwrap();
        assert!(segments.is_empty());
    }

    #[test]
    fn test_create_transcript_segments_single() {
        let transcripts = vec![
            ("Hello world".to_string(), 0.0, 1500.0), // 0-1.5 seconds
        ];
        let segments = create_transcript_segments(&transcripts, test_recording_start()).unwrap();

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "Hello world");
        assert_eq!(segments[0].audio_start_time, Some(0.0));
        assert_eq!(segments[0].audio_end_time, Some(1.5));
        assert_eq!(segments[0].duration, Some(1.5));
        assert_eq!(segments[0].timestamp, "2026-08-30T12:00:00.000Z");
    }

    #[test]
    fn test_create_transcript_segments_multiple() {
        let transcripts = vec![
            ("First segment".to_string(), 0.0, 2000.0),      // 0-2 seconds
            ("Second segment".to_string(), 3000.0, 5000.0),  // 3-5 seconds
            ("Third segment".to_string(), 6500.0, 8000.0),   // 6.5-8 seconds
        ];
        let segments = create_transcript_segments(&transcripts, test_recording_start()).unwrap();

        assert_eq!(segments.len(), 3);

        // First segment
        assert_eq!(segments[0].text, "First segment");
        assert_eq!(segments[0].audio_start_time, Some(0.0));
        assert_eq!(segments[0].audio_end_time, Some(2.0));
        assert_eq!(segments[0].duration, Some(2.0));

        // Second segment
        assert_eq!(segments[1].text, "Second segment");
        assert_eq!(segments[1].audio_start_time, Some(3.0));
        assert_eq!(segments[1].audio_end_time, Some(5.0));
        assert_eq!(segments[1].duration, Some(2.0));

        // Third segment
        assert_eq!(segments[2].text, "Third segment");
        assert_eq!(segments[2].audio_start_time, Some(6.5));
        assert_eq!(segments[2].audio_end_time, Some(8.0));
        assert_eq!(segments[2].duration, Some(1.5));
        assert_eq!(segments[2].timestamp, "2026-08-30T12:00:06.500Z");
    }

    #[test]
    fn test_create_transcript_segments_trims_whitespace() {
        let transcripts = vec![
            ("  Hello with spaces  ".to_string(), 0.0, 1000.0),
        ];
        let segments = create_transcript_segments(&transcripts, test_recording_start()).unwrap();

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "Hello with spaces");
    }

    #[test]
    fn test_create_transcript_segments_generates_unique_ids() {
        let transcripts = vec![
            ("Segment one".to_string(), 0.0, 1000.0),
            ("Segment two".to_string(), 1000.0, 2000.0),
        ];
        let segments = create_transcript_segments(&transcripts, test_recording_start()).unwrap();

        assert_eq!(segments.len(), 2);
        assert_ne!(segments[0].id, segments[1].id);
        assert!(segments[0].id.starts_with("transcript-"));
        assert!(segments[1].id.starts_with("transcript-"));
    }

    #[test]
    fn test_cancellation_flag() {
        // Reset flag to known state
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
        RETRANSCRIPTION_IN_PROGRESS.store(false, Ordering::SeqCst);

        assert!(!is_retranscription_in_progress());

        // Test cancellation
        cancel_retranscription();
        assert!(RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst));

        // Reset for other tests
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn test_vad_redemption_time_constant() {
        // Batch processing uses 2000ms to bridge natural pauses in full-file VAD
        assert_eq!(VAD_REDEMPTION_TIME_MS, 2000);
    }

    #[test]
    fn test_find_audio_file_common_candidates() {
        let dir = tempfile::tempdir().unwrap();

        // No audio file → error
        assert!(find_audio_file(dir.path()).is_err());

        // Create audio.mp4 — should be found first
        std::fs::write(dir.path().join("audio.mp4"), b"fake").unwrap();
        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "audio.mp4");
    }

    #[test]
    fn dual_track_sources_preserve_deterministic_speaker_hints() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mic.mp4"), b"mic").unwrap();
        std::fs::write(dir.path().join("system.mp4"), b"system").unwrap();
        let fallback = dir.path().join("audio.mp4");
        let sources = find_retranscription_sources(dir.path(), &fallback);

        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].speaker_hint, Some("You"));
        assert_eq!(sources[1].speaker_hint, Some("Guest"));
    }

    #[test]
    fn mixed_source_has_no_speaker_hint() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("audio.mp4");
        let sources = find_retranscription_sources(dir.path(), &fallback);

        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].speaker_hint, None);
    }

    #[test]
    fn source_hints_stay_aligned_with_successful_transcripts() {
        let transcripts = vec![
            ("Hello one two three".to_string(), 14_970.0, 18_880.0),
            ("Remote speech".to_string(), 16_770.0, 26_980.0),
        ];
        let segments = create_source_labeled_segments(
            &transcripts,
            &[Some("You"), Some("Guest")],
            test_recording_start(),
        )
        .unwrap();

        assert_eq!(segments[0].speaker.as_deref(), Some("You"));
        assert_eq!(segments[1].speaker.as_deref(), Some("Guest"));
        assert_eq!(segments[0].audio_start_time, Some(14.97));
        assert_eq!(segments[0].timestamp, "2026-08-30T12:00:14.970Z");
    }

    #[test]
    fn retained_tracks_are_transcribed_separately() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("audio.mp4");
        std::fs::write(&fallback, b"mixed").unwrap();
        std::fs::write(dir.path().join("mic.mp4"), b"mic").unwrap();
        std::fs::write(dir.path().join("system.mp4"), b"system").unwrap();

        let sources = find_retranscription_sources(dir.path(), &fallback);

        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].label, "microphone");
        assert_eq!(sources[0].positive_threshold, 0.20);
        assert_eq!(sources[0].negative_threshold, 0.10);
        assert_eq!(sources[1].label, "system audio");
    }

    /// Writes a complete working-track pair, as a finished recording leaves it.
    fn write_working_tracks(folder: &Path, tracks: &[&str]) {
        for track in tracks {
            let path = super::super::working_track::working_track_path(folder, track);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"working").unwrap();
        }
    }

    #[test]
    fn the_working_tracks_are_read_in_place_of_the_delivery_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("audio.mp4");
        std::fs::write(&fallback, b"mixed").unwrap();
        std::fs::write(dir.path().join("mic.mp4"), b"mic").unwrap();
        std::fs::write(dir.path().join("system.mp4"), b"system").unwrap();
        write_working_tracks(dir.path(), &["mic", "system"]);

        let sources = find_retranscription_sources(dir.path(), &fallback);

        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].path.extension().unwrap(), "flac");
        assert_eq!(sources[1].path.extension().unwrap(), "flac");
        // Which source a track is, and how it is read, must not change with it.
        assert_eq!(sources[0].speaker_hint, Some("You"));
        assert_eq!(sources[1].speaker_hint, Some("Guest"));
        assert_eq!(sources[0].positive_threshold, 0.20);
    }

    #[test]
    fn half_a_working_pair_is_ignored_rather_than_transcribed_alone() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("audio.mp4");
        std::fs::write(&fallback, b"mixed").unwrap();
        std::fs::write(dir.path().join("mic.mp4"), b"mic").unwrap();
        std::fs::write(dir.path().join("system.mp4"), b"system").unwrap();
        write_working_tracks(dir.path(), &["mic"]);

        let sources = find_retranscription_sources(dir.path(), &fallback);

        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].path, dir.path().join("mic.mp4"));
        assert_eq!(sources[1].path, dir.path().join("system.mp4"));
    }

    #[test]
    fn working_tracks_do_not_stand_in_for_a_missing_recording() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("audio.mp4"), b"mixed").unwrap();
        write_working_tracks(dir.path(), &["mic", "system"]);

        // The mixed recording is what playback and the fallback path look for;
        // derived audio in `.work/` must never be offered in its place.
        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "audio.mp4");
    }

    #[test]
    fn old_recordings_fall_back_to_mixed_audio() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("audio.mp4");
        std::fs::write(&fallback, b"mixed").unwrap();

        let sources = find_retranscription_sources(dir.path(), &fallback);

        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].label, "mixed audio");
        assert_eq!(sources[0].path, fallback);
    }

    #[test]
    fn incomplete_retained_tracks_fall_back_to_mixed_audio() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("audio.mp4");
        std::fs::write(&fallback, b"mixed").unwrap();
        std::fs::write(dir.path().join("mic.mp4"), b"mic").unwrap();

        let sources = find_retranscription_sources(dir.path(), &fallback);

        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].label, "mixed audio");
        assert_eq!(sources[0].path, fallback);
    }

    #[test]
    fn test_find_audio_file_non_mp4_extensions() {
        let dir = tempfile::tempdir().unwrap();

        // Create audio.wav (imported as .wav, not .mp4)
        std::fs::write(dir.path().join("audio.wav"), b"fake").unwrap();
        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "audio.wav");
    }

    #[test]
    fn test_find_audio_file_fallback_scan() {
        let dir = tempfile::tempdir().unwrap();

        // Create a file with an audio extension but non-standard name
        std::fs::write(dir.path().join("my_recording.flac"), b"fake").unwrap();
        // Also add a non-audio file that should be ignored
        std::fs::write(dir.path().join("notes.txt"), b"text").unwrap();

        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "my_recording.flac");
    }

    #[test]
    fn test_find_audio_file_priority_order() {
        let dir = tempfile::tempdir().unwrap();

        // Create both audio.m4a and audio.mp4 — mp4 should win (listed first in candidates)
        std::fs::write(dir.path().join("audio.m4a"), b"fake").unwrap();
        std::fs::write(dir.path().join("audio.mp4"), b"fake").unwrap();
        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "audio.mp4");
    }

    #[test]
    fn test_find_audio_file_empty_folder() {
        let dir = tempfile::tempdir().unwrap();
        let result = find_audio_file(dir.path());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("No audio file found"));
    }

    #[test]
    fn test_find_audio_file_nonexistent_folder() {
        let result = find_audio_file(Path::new("/nonexistent/path/12345"));
        assert!(result.is_err());
    }

    #[test]
    fn test_audio_extensions_constant() {
        // Verify all expected formats are covered
        assert!(AUDIO_EXTENSIONS.contains(&"mp4"));
        assert!(AUDIO_EXTENSIONS.contains(&"m4a"));
        assert!(AUDIO_EXTENSIONS.contains(&"wav"));
        assert!(AUDIO_EXTENSIONS.contains(&"mp3"));
        assert!(AUDIO_EXTENSIONS.contains(&"flac"));
        assert!(AUDIO_EXTENSIONS.contains(&"ogg"));
        assert!(AUDIO_EXTENSIONS.contains(&"aac"));
        // FFmpeg-backed formats
        assert!(AUDIO_EXTENSIONS.contains(&"mkv"));
        assert!(AUDIO_EXTENSIONS.contains(&"webm"));
        assert!(AUDIO_EXTENSIONS.contains(&"wma"));
        // Non-audio formats
        assert!(!AUDIO_EXTENSIONS.contains(&"txt"));
        assert!(!AUDIO_EXTENSIONS.contains(&"pdf"));
    }
}
