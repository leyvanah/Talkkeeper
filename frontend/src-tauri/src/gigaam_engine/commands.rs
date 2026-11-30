// gigaam_engine/commands.rs
//
// Tauri commands for the GigaAM engine, mirroring the Parakeet ones so the
// settings screen can drive both the same way.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{command, AppHandle, Emitter, Runtime};

use super::engine::{
    DownloadProgress, GigaamEngine, GigaamModelStatus, ModelVersion, DOWNLOAD_CANCELLED_MESSAGE,
    MODEL_NAME, V4_MODEL_NAME,
};

/// Global engine, created on first use.
pub static GIGAAM_ENGINE: Mutex<Option<Arc<GigaamEngine>>> = Mutex::new(None);
static GIGAAM_V4_ENGINE: Mutex<Option<Arc<GigaamEngine>>> = Mutex::new(None);

static MODELS_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Point the engine at the app's models directory during startup.
pub fn set_models_directory<R: Runtime>(app: &AppHandle<R>) {
    let _ = app; // portable build resolves models relative to the executable
    let models_dir = crate::paths::models_dir();

    if !models_dir.exists() {
        if let Err(e) = std::fs::create_dir_all(&models_dir) {
            log::error!("Failed to create models directory: {}", e);
            return;
        }
    }

    *MODELS_DIR.lock().unwrap() = Some(models_dir);
}

fn engine() -> Option<Arc<GigaamEngine>> {
    GIGAAM_ENGINE.lock().unwrap().as_ref().cloned()
}

pub(crate) fn engines() -> Vec<Arc<GigaamEngine>> {
    [&GIGAAM_ENGINE, &GIGAAM_V4_ENGINE]
        .into_iter()
        .filter_map(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .collect()
}

pub(crate) fn engine_for_model(model_name: Option<&str>) -> Result<Arc<GigaamEngine>, String> {
    let (version, slot) = match model_name {
        None | Some("" | MODEL_NAME) => (ModelVersion::V3, &GIGAAM_ENGINE),
        Some(V4_MODEL_NAME) => (ModelVersion::V4, &GIGAAM_V4_ENGINE),
        Some(name) => return Err(format!("Unknown GigaAM model: {name}")),
    };
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(engine) = guard.as_ref() {
        return Ok(engine.clone());
    }
    let models_dir = MODELS_DIR.lock().unwrap().clone();
    let created = Arc::new(
        GigaamEngine::for_version(models_dir, version)
            .map_err(|e| format!("Failed to initialize GigaAM engine: {e}"))?,
    );
    *guard = Some(created.clone());
    Ok(created)
}

#[command]
pub async fn gigaam_init() -> Result<(), String> {
    engine_for_model(None).map(|_| ())
}

#[command]
pub async fn gigaam_get_model_status(
    model_name: Option<String>,
) -> Result<GigaamModelStatus, String> {
    let engine = engine_for_model(model_name.as_deref())?;
    Ok(engine.status().await)
}

#[command]
pub async fn gigaam_is_model_loaded() -> Result<bool, String> {
    let Some(engine) = engine() else {
        return Ok(false);
    };
    Ok(engine.is_model_loaded().await)
}

#[command]
pub async fn gigaam_load_model<R: Runtime>(app_handle: AppHandle<R>) -> Result<(), String> {
    gigaam_init().await?;
    let engine = engine().ok_or("GigaAM engine not initialized")?;

    // Free the built-in LLM before loading STT so they never share memory
    crate::audio::common::prepare_for_stt().await;

    let _ = app_handle.emit(
        "gigaam-model-loading-started",
        serde_json::json!({ "modelName": MODEL_NAME }),
    );

    match engine.load_model().await {
        Ok(()) => {
            crate::audio::common::mark_stt_activity();
            let _ = app_handle.emit(
                "gigaam-model-loading-completed",
                serde_json::json!({ "modelName": MODEL_NAME }),
            );
            Ok(())
        }
        Err(error) => {
            let message = error.to_string();
            let _ = app_handle.emit(
                "gigaam-model-loading-failed",
                serde_json::json!({ "modelName": MODEL_NAME, "error": message }),
            );
            Err(message)
        }
    }
}

#[command]
pub async fn gigaam_unload_model() -> Result<bool, String> {
    let Some(engine) = engine() else {
        return Ok(false);
    };
    Ok(engine.unload_model().await)
}

#[command]
pub async fn gigaam_download_model<R: Runtime>(
    app_handle: AppHandle<R>,
    model_name: Option<String>,
) -> Result<(), String> {
    let name = model_name.as_deref().unwrap_or(MODEL_NAME);
    let engine = engine_for_model(Some(name))?;
    let progress_name = name.to_owned();

    let emitter = app_handle.clone();
    let _ = app_handle.emit(
        "gigaam-model-download-started",
        serde_json::json!({ "modelName": name }),
    );

    let result = engine
        .download_model(Some(Box::new(move |progress: DownloadProgress| {
            let _ = emitter.emit(
                "gigaam-model-download-progress",
                serde_json::json!({
                    "modelName": progress_name,
                    "progress": progress,
                }),
            );
        })))
        .await;

    match result {
        Ok(()) => {
            let _ = app_handle.emit(
                "gigaam-model-download-complete",
                serde_json::json!({ "modelName": name }),
            );
            Ok(())
        }
        Err(error) => {
            let message = error.to_string();
            let event = if message.contains(DOWNLOAD_CANCELLED_MESSAGE) {
                "gigaam-model-download-cancelled"
            } else {
                "gigaam-model-download-failed"
            };
            let _ = app_handle.emit(
                event,
                serde_json::json!({ "modelName": name, "error": message }),
            );
            Err(message)
        }
    }
}

#[command]
pub async fn gigaam_cancel_download(model_name: Option<String>) -> Result<(), String> {
    engine_for_model(model_name.as_deref())?.cancel_download();
    Ok(())
}

#[command]
pub async fn gigaam_delete_model(model_name: Option<String>) -> Result<(), String> {
    let engine = engine_for_model(model_name.as_deref())?;
    let _guard = crate::audio::common::acquire_engine_lifecycle_lock().await;
    engine.delete_model().await.map_err(|e| e.to_string())
}
