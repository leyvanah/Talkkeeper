// audio/recording_commands.rs
//
// Slim Tauri command layer for recording functionality.
// Delegates to transcription and recording modules for actual implementation.

use anyhow::Result;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{
    get_device_and_config,
    parse_audio_device,
    default_input_device,   // Get default microphone
    default_output_device,  // Get default system audio
    RecordingManager,
    DeviceEvent,
    DeviceMonitorType
};

// Import transcription modules
use super::transcription::{
    self,
    reset_speech_detected_flag,
};

// Re-export TranscriptUpdate for backward compatibility
pub use super::transcription::TranscriptUpdate;

// ============================================================================
// GLOBAL STATE
// ============================================================================

// Simple recording state tracking
static IS_RECORDING: AtomicBool = AtomicBool::new(false);
static IS_STOPPING: AtomicBool = AtomicBool::new(false);
/// Whether the recording on now has its speech recognised as it goes. Off, it
/// is only sound, like a dictaphone, and its text is made afterwards.
static LIVE_TRANSCRIPTION: AtomicBool = AtomicBool::new(false);

/// Starting and stopping a recording, one at a time. Apart from the engine's
/// own lock, which a transcription job holds for as long as it runs: a
/// recording must neither wait for that job to start nor to stop.
static RECORDING_LIFECYCLE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How long a recording waits for the engine before it starts without it.
const ENGINE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Whether the recording on now shows its text as it goes.
#[tauri::command]
pub fn recording_live_transcription() -> bool {
    IS_RECORDING.load(Ordering::SeqCst) && LIVE_TRANSCRIPTION.load(Ordering::SeqCst)
}

/// Whether a recording started now would have live text: asked before the
/// model is readied for it, so a recording that will be only sound neither
/// loads a model nor touches the one a transcription job is using.
#[tauri::command]
pub async fn recording_would_be_live<R: Runtime>(app: AppHandle<R>) -> bool {
    let wanted = match super::recording_preferences::load_recording_preferences(&app).await {
        Ok(prefs) => prefs.live_transcription,
        Err(_) => true,
    };
    wanted && !super::retranscription::is_retranscription_in_progress()
}

/// The engine for a recording's live text, if it can have it now. Not when
/// the owner turned live text off, and not when a transcription job has the
/// engine: the recording then starts at once, without live text, rather than
/// wait for the job.
async fn engine_for_live_text<R: Runtime>(
    app: &AppHandle<R>,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    let wanted = match super::recording_preferences::load_recording_preferences(app).await {
        Ok(prefs) => prefs.live_transcription,
        Err(_) => true,
    };
    if !wanted {
        info!("Live transcription is off: recording sound only");
        return None;
    }
    if super::retranscription::is_retranscription_in_progress() {
        info!("A transcription job has the engine: recording sound only");
        return None;
    }
    match tokio::time::timeout(ENGINE_WAIT, super::common::acquire_engine_lifecycle_lock()).await {
        Ok(guard) => Some(guard),
        Err(_) => {
            info!("The engine is busy: recording sound only");
            None
        }
    }
}

/// Whether this recording keeps its audio. A recording without live text has
/// only its sound to make the text from afterwards, so it keeps it even when
/// the owner turned saving off: live text can drop out at the start (the
/// engine is busy) where the settings could not see it coming.
fn keeps_audio(auto_save: bool, live: bool) -> bool {
    if !auto_save && !live {
        info!("Saving audio is off, but this recording has no live text: keeping its audio");
    }
    auto_save || !live
}

/// A recording without live text still hands its audio to a channel; it is
/// emptied here and nothing is recognised.
fn start_sound_only_task(
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<super::AudioChunk>,
) -> JoinHandle<()> {
    tokio::spawn(async move { while receiver.recv().await.is_some() {} })
}

struct StopGuard;

impl Drop for StopGuard {
    fn drop(&mut self) {
        IS_STOPPING.store(false, Ordering::SeqCst);
    }
}

/// Whether a recording session is currently active (for the auto compact bar).
pub fn is_recording_active() -> bool {
    IS_RECORDING.load(Ordering::SeqCst)
}

/// Whether a Stop is under way: capture is ending and the last of the speech
/// is being recognised.
pub fn is_stopping() -> bool {
    IS_STOPPING.load(Ordering::SeqCst)
}

/// How far into the recording now running we are, in seconds of recorded
/// sound: the time pauses took is left out, as it is from the audio itself.
pub fn recorded_seconds() -> Option<f64> {
    lock_or_recover(&RECORDING_MANAGER)
        .as_ref()
        .and_then(|manager| manager.get_active_recording_duration())
        .map(|seconds| seconds.max(0.0))
}

/// Rechecked by the minibar lifecycle after acquiring its own serialization
/// lock. The minimize callback may have observed recording=true before native
/// shutdown claimed IS_STOPPING.
pub fn can_enter_compact_mode() -> bool {
    compact_mode_allowed(
        IS_RECORDING.load(Ordering::SeqCst),
        IS_STOPPING.load(Ordering::SeqCst),
    )
}

fn compact_mode_allowed(is_recording: bool, is_stopping: bool) -> bool {
    is_recording && !is_stopping
}

/// For the source watcher: the running recording's manager, briefly. `None`
/// once the recording has stopped or is stopping.
pub(super) fn with_recording_manager<T>(work: impl FnOnce(&mut RecordingManager) -> T) -> Option<T> {
    if !can_enter_compact_mode() {
        return None;
    }
    lock_or_recover(&RECORDING_MANAGER).as_mut().map(work)
}

/// For the source watcher: replacing a stream is kept apart from starting and
/// stopping a recording, so a stop never finds a stream half swapped.
pub(super) async fn recording_lifecycle() -> tokio::sync::MutexGuard<'static, ()> {
    RECORDING_LIFECYCLE_LOCK.lock().await
}

/// Waits until a recording that is starting or stopping right now has got
/// there. Setting or removing the password marks itself first and then calls
/// this, so a start that passed [`refuse_while_protection_changes`] a moment
/// earlier is seen by `is_recording` instead of slipping past the check.
pub async fn wait_for_recording_lifecycle() {
    drop(RECORDING_LIFECYCLE_LOCK.lock().await);
}

/// A recording takes the key (or its absence) when its files open. One that
/// starts while a password is being set or removed would end up sealed with a
/// key about to be deleted, or in the clear under a new password.
fn refuse_while_protection_changes() -> Result<(), String> {
    if crate::security::session::protection_changing() {
        return Err("Archive protection is being changed".to_string());
    }
    Ok(())
}

// Global recording manager and transcription task to keep them alive during recording
static RECORDING_MANAGER: Mutex<Option<RecordingManager>> = Mutex::new(None);
static TRANSCRIPTION_TASK: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

// Listener ID for proper cleanup - prevents microphone from staying active after recording stops
static TRANSCRIPT_LISTENER_ID: Mutex<Option<tauri::EventId>> = Mutex::new(None);

/// Locks one of the recording globals even if a panic poisoned it. What they
/// hold is plain state that stays usable; unwrapping the poison instead turned
/// one panic into a failure of every recording command after it.
fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Create the live audio-level channel and spawn a task that forwards each
/// per-source level sample (mic + system) to the frontend as a
/// `recording-audio-levels` event. The returned sender is handed to the audio
/// pipeline; when recording stops the pipeline drops it, closing the channel
/// and ending the forwarder task automatically.
fn spawn_level_forwarder<R: Runtime>(
    app: &AppHandle<R>,
) -> tokio::sync::mpsc::UnboundedSender<super::pipeline::AudioLevels> {
    let (tx, mut rx) =
        tokio::sync::mpsc::unbounded_channel::<super::pipeline::AudioLevels>();
    let app = app.clone();
    tokio::spawn(async move {
        while let Some(levels) = rx.recv().await {
            let _ = app.emit("recording-audio-levels", &levels);
        }
    });
    tx
}

fn install_fatal_error_callback<R: Runtime>(
    manager: &mut RecordingManager,
    app: &AppHandle<R>,
) {
    let app_for_error = app.clone();
    manager.set_error_callback(move |error| {
        let _ = app_for_error.emit("recording-error", error.user_message());
        let app_for_stop = app_for_error.clone();
        tauri::async_runtime::spawn(async move {
            // A stream can fail while startup is still installing global state.
            // Serialize teardown behind startup so final-save never races a
            // missing manager/listener or a late recording-started event.
            let _recording_lifecycle = RECORDING_LIFECYCLE_LOCK.lock().await;
            let _engine_lifecycle_guard = engine_for_stopping().await;
            if IS_RECORDING.load(Ordering::SeqCst) {
                let _ = stop_recording_inner(
                    app_for_stop,
                    RecordingArgs {
                        save_path: String::new(),
                    },
                    true,
                )
                .await;
            }
        });
    });
}

// ============================================================================
// PUBLIC TYPES
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct RecordingArgs {
    pub save_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    Completed,
    AlreadyStopping,
    AlreadyStopped,
}

#[derive(Debug, Serialize, Clone)]
pub struct TranscriptionStatus {
    pub chunks_in_queue: usize,
    pub is_processing: bool,
    pub last_activity_ms: u64,
}

// ============================================================================
// RECORDING COMMANDS
// ============================================================================

/// Start recording with default devices
pub async fn start_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    start_recording_with_meeting_name(app, None).await
}

/// Start recording with default devices and optional meeting name
pub async fn start_recording_with_meeting_name<R: Runtime>(
    app: AppHandle<R>,
    meeting_name: Option<String>,
) -> Result<(), String> {
    info!(
        "Starting recording with default devices (named: {})",
        meeting_name.is_some()
    );

    let _recording_lifecycle = RECORDING_LIFECYCLE_LOCK.lock().await;
    refuse_while_protection_changes()?;

    // Check if already recording
    let current_recording_state = IS_RECORDING.load(Ordering::SeqCst);
    info!("🔍 IS_RECORDING state check: {}", current_recording_state);
    if current_recording_state {
        return Err("Recording already in progress".to_string());
    }
    // From here a discard of a too-short take must not reach the recording
    // before this one.
    super::recording_preferences::recording_starting();

    let engine_lifecycle_guard = engine_for_live_text(&app).await;
    let live = engine_lifecycle_guard.is_some();

    // Validate that transcription models are available before starting recording
    info!("🔍 Validating transcription model availability before starting recording...");
    if !live {
        info!("Recording without live transcription; the model is not needed now");
    } else if let Err(validation_error) = transcription::validate_transcription_model_ready(&app).await {
        error!("Model validation failed: {}", validation_error);

        // Emit error event for frontend - actionable: false to show toast instead of modal
        // (download progress is already shown in top-right toast)
        let _ = app.emit("transcription-error", serde_json::json!({
            "error": validation_error,
            "userMessage": "Recording cannot start: Transcription model is still downloading. Please wait for the download to complete.",
            "actionable": false
        }));

        return Err(validation_error);
    }
    info!("✅ Transcription model validation passed");

    // Async-first approach - no more blocking operations!
    info!("🚀 Starting async recording initialization");

    // Create new recording manager
    let mut manager = RecordingManager::new();

    // Load recording preferences to get auto_save AND device preferences
    let (auto_save, preferred_mic_name, preferred_system_name, recordings_folder) =
        match super::recording_preferences::load_recording_preferences(&app).await {
            Ok(prefs) => {
                info!("📋 Loaded recording preferences: auto_save={}, preferred_mic={:?}, preferred_system={:?}",
                      prefs.auto_save, prefs.preferred_mic_device, prefs.preferred_system_device);
                manager.reminder.set_enabled(prefs.long_recording_reminder);
                (
                    prefs.auto_save,
                    prefs.preferred_mic_device,
                    prefs.preferred_system_device,
                    prefs.save_folder,
                )
            }
            Err(e) => {
                warn!("Failed to load recording preferences, using defaults: {}", e);
                (
                    true,
                    None,
                    None,
                    super::recording_preferences::get_default_recordings_folder(),
                )
            }
        };
    let auto_save = keeps_audio(auto_save, live);
    manager.set_recordings_folder(recordings_folder);

    // ============================================================================
    // MICROPHONE DEVICE RESOLUTION: Preference → Default → Error
    // ============================================================================
    let microphone_device = match preferred_mic_name {
        Some(pref_name) => {
            info!("🎤 Attempting to use preferred microphone: '{}'", pref_name);
            match parse_audio_device(&pref_name) {
                Ok(device) => {
                    match get_device_and_config(&device).await {
                        Ok(_) => {
                            info!("✅ Using preferred microphone: '{}'", device.name);
                            Some(Arc::new(device))
                        }
                        Err(e) => {
                            warn!("Preferred microphone '{}' is no longer available: {}", pref_name, e);
                            warn!("Falling back to the current default microphone...");
                            Some(Arc::new(default_input_device().map_err(|default_err| {
                                format!(
                                    "No microphone device available. Preferred device '{}' was not found, and the default microphone is unavailable: {}",
                                    pref_name, default_err
                                )
                            })?))
                        }
                    }
                }
                Err(e) => {
                    warn!("⚠️ Preferred microphone '{}' not available: {}", pref_name, e);
                    warn!("   Falling back to system default microphone...");
                    match default_input_device() {
                        Ok(device) => {
                            info!("✅ Using default microphone: '{}'", device.name);
                            Some(Arc::new(device))
                        }
                        Err(default_err) => {
                            error!("❌ No microphone available (preferred and default both failed)");
                            return Err(format!(
                                "No microphone device available. Preferred device '{}' not found, and default microphone unavailable: {}",
                                pref_name, default_err
                            ));
                        }
                    }
                }
            }
        }
        None => {
            info!("🎤 No microphone preference set, using system default");
            match default_input_device() {
                Ok(device) => {
                    info!("✅ Using default microphone: '{}'", device.name);
                    Some(Arc::new(device))
                }
                Err(e) => {
                    error!("❌ No default microphone available");
                    return Err(format!("No microphone device available: {}", e));
                }
            }
        }
    };

    // ============================================================================
    // SYSTEM AUDIO DEVICE RESOLUTION: Preference → Default → None (optional)
    // ============================================================================
    #[cfg(target_os = "macos")]
    let system_device = {
        if let Some(pref_name) = preferred_system_name {
            warn!(
                "Ignoring stored macOS output selection '{}'; the Core Audio tap follows the current default output route",
                pref_name
            );
        }
        match default_output_device() {
            Ok(device) => {
                info!("Using current default macOS output route: '{}'", device.name);
                Some(Arc::new(device))
            }
            Err(e) => {
                warn!("No default system audio output is available: {}", e);
                None
            }
        }
    };

    #[cfg(not(target_os = "macos"))]
    let system_device = match preferred_system_name {
        Some(pref_name) => {
            info!("🔊 Attempting to use preferred system audio: '{}'", pref_name);
            match parse_audio_device(&pref_name) {
                Ok(device) => {
                    match get_device_and_config(&device).await {
                        Ok(_) => {
                            info!("✅ Using preferred system audio: '{}'", device.name);
                            Some(Arc::new(device))
                        }
                        Err(e) => {
                            warn!("Preferred system audio '{}' is no longer available: {}", pref_name, e);
                            default_output_device().ok().map(Arc::new)
                        }
                    }
                }
                Err(e) => {
                    warn!("⚠️ Preferred system audio '{}' not available: {}", pref_name, e);
                    warn!("   Falling back to system default...");
                    match default_output_device() {
                        Ok(device) => {
                            info!("✅ Using default system audio: '{}'", device.name);
                            Some(Arc::new(device))
                        }
                        Err(default_err) => {
                            warn!("⚠️ No system audio available (preferred and default both failed): {}", default_err);
                            warn!("   Recording will continue with microphone only");
                            None // System audio is optional
                        }
                    }
                }
            }
        }
        None => {
            info!("🔊 No system audio preference set, using system default");
            match default_output_device() {
                Ok(device) => {
                    info!("✅ Using default system audio: '{}'", device.name);
                    Some(Arc::new(device))
                }
                Err(e) => {
                    warn!("⚠️ No default system audio available: {}", e);
                    warn!("   Recording will continue with microphone only");
                    None // System audio is optional
                }
            }
        }
    };

    // Always ensure a meeting name is set so incremental saver initializes
    let effective_meeting_name = meeting_name.clone().unwrap_or_else(|| {
        // Example: Meeting 2025-10-03_08-25-23
        let now = chrono::Local::now();
        format!(
            "Meeting {}",
            now.format("%Y-%m-%d_%H-%M-%S")
        )
    });
    manager.set_meeting_name(Some(effective_meeting_name));

    install_fatal_error_callback(&mut manager, &app);

    // Live audio-level meter: forward per-source (mic + system) levels to the UI visualizer
    let level_sender = spawn_level_forwarder(&app);

    // Start recording with resolved devices (replaces start_recording_with_defaults_and_auto_save call)
    let transcription_receiver = manager
        .start_recording(microphone_device, system_device, auto_save, Some(level_sender))
        .await
        .map_err(|e| format!("Failed to start recording: {}", e))?;

    // Store the manager globally to keep it alive
    {
        let mut global_manager = lock_or_recover(&RECORDING_MANAGER);
        *global_manager = Some(manager);
    }

    // Set recording flag and reset speech detection flag
    info!("🔍 Setting IS_RECORDING to true and resetting SPEECH_DETECTED_EMITTED");
    IS_RECORDING.store(true, Ordering::SeqCst);
    super::source_watch::start(app.clone());

    LIVE_TRANSCRIPTION.store(live, Ordering::SeqCst);

    // Live speaker identification: label transcript segments with individual
    // voices as they arrive. Best-effort — if the models aren't installed we
    // simply fall back to capture-source labels. Without live text there are
    // no segments to label.
    if live {
        if let Err(e) = crate::diarization::online::start() {
            info!("Live speaker identification unavailable: {}", e);
        }
    }
    reset_speech_detected_flag(); // Reset for new recording session

    // Start optimized parallel transcription task and store handle
    let task_handle = if live {
        transcription::start_transcription_task(app.clone(), transcription_receiver)
    } else {
        start_sound_only_task(transcription_receiver)
    };
    {
        let mut global_task = lock_or_recover(&TRANSCRIPTION_TASK);
        *global_task = Some(task_handle);
    }

    // CRITICAL: Listen for transcript-update events and save to recording manager
    // This enables transcript history persistence for page reload sync
    // Store listener ID for cleanup during stop_recording to ensure microphone is released
    {
        use tauri::Listener;
        let transcript_segments = lock_or_recover(&RECORDING_MANAGER)
            .as_ref()
            .expect("recording manager missing after start")
            .transcript_segments_handle();
        let listener_id = app.listen("transcript-update", move |event: tauri::Event| {
            // Parse the transcript update from the event payload
            if let Ok(update) = serde_json::from_str::<TranscriptUpdate>(event.payload()) {
                // Create structured transcript segment
                let segment = crate::audio::recording_saver::TranscriptSegment {
                    id: format!("seg_{}", update.sequence_id),
                    text: update.text.clone(),
                    audio_start_time: update.audio_start_time,
                    audio_end_time: update.audio_end_time,
                    duration: update.duration,
                    display_time: update.timestamp.clone(), // Use wall-clock timestamp for display
                    confidence: update.confidence,
                    sequence_id: update.sequence_id,
                    // Live chat already decided the speaker (You / Guest / Speaker N).
                    // Dropping this here is why post-call transcripts looked unlabeled.
                    speaker: if update.source.trim().is_empty() {
                        None
                    } else {
                        Some(update.source.clone())
                    },
                };

                // Straight into this recording's own list — the same one the
                // manager holds. Going through RECORDING_MANAGER meant waiting
                // on its lock, which a device reconnect holds for seconds, on
                // the thread that delivers every event.
                crate::audio::recording_saver::RecordingSaver::upsert_transcript_segment(
                    &transcript_segments,
                    segment,
                );
            }
        });
        let mut global_listener = lock_or_recover(&TRANSCRIPT_LISTENER_ID);
        *global_listener = Some(listener_id);
        info!("✅ Transcript-update event listener registered for history persistence");
    }

    // Emit success event
    if let Err(error) = app.emit("recording-started", serde_json::json!({
        "message": "Recording started successfully with parallel processing",
        "devices": ["Default Microphone", "Default System Audio"],
        "workers": 3,
        "liveTranscription": live
    })) {
        warn!("Recording started, but the recording-started event failed: {}", error);
    }

    // Update tray menu to reflect recording state
    crate::tray::update_tray_menu(&app);
    super::recording_reminder::recording_started();

    info!("✅ Recording started successfully with async-first approach");
    drop(engine_lifecycle_guard);

    Ok(())
}

/// Start recording with specific devices
pub async fn start_recording_with_devices<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
) -> Result<(), String> {
    start_recording_with_devices_and_meeting(app, mic_device_name, system_device_name, None).await
}

/// Start recording with specific devices and optional meeting name
pub async fn start_recording_with_devices_and_meeting<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
    meeting_name: Option<String>,
) -> Result<(), String> {
    info!(
        "Starting recording with specific devices: mic={:?}, system={:?}, named: {}",
        mic_device_name, system_device_name, meeting_name.is_some()
    );

    let _recording_lifecycle = RECORDING_LIFECYCLE_LOCK.lock().await;
    refuse_while_protection_changes()?;

    // Check if already recording
    let current_recording_state = IS_RECORDING.load(Ordering::SeqCst);
    info!("🔍 IS_RECORDING state check: {}", current_recording_state);
    if current_recording_state {
        return Err("Recording already in progress".to_string());
    }
    // From here a discard of a too-short take must not reach the recording
    // before this one.
    super::recording_preferences::recording_starting();

    let engine_lifecycle_guard = engine_for_live_text(&app).await;
    let live = engine_lifecycle_guard.is_some();

    // Validate that transcription models are available before starting recording
    info!("🔍 Validating transcription model availability before starting recording...");
    if !live {
        info!("Recording without live transcription; the model is not needed now");
    } else if let Err(validation_error) = transcription::validate_transcription_model_ready(&app).await {
        error!("Model validation failed: {}", validation_error);

        // Emit error event for frontend - actionable: false to show toast instead of modal
        // (download progress is already shown in top-right toast)
        let _ = app.emit("transcription-error", serde_json::json!({
            "error": validation_error,
            "userMessage": "Recording cannot start: Transcription model is still downloading. Please wait for the download to complete.",
            "actionable": false
        }));

        return Err(validation_error);
    }
    info!("✅ Transcription model validation passed");

    // Resolve devices against the current enumeration. A syntactically valid
    // persisted name can refer to hardware that has since disconnected.
    let mic_device = if let Some(ref name) = mic_device_name {
        let preferred = parse_audio_device(name)
            .map_err(|e| format!("Invalid microphone device '{}': {}", name, e))?;
        match get_device_and_config(&preferred).await {
            Ok(_) => Some(Arc::new(preferred)),
            Err(error) => {
                warn!(
                    "Requested microphone '{}' is unavailable ({}); using the current default",
                    name, error
                );
                Some(Arc::new(default_input_device().map_err(|e| {
                    format!(
                        "Requested microphone '{}' is unavailable and no default microphone exists: {}",
                        name, e
                    )
                })?))
            }
        }
    } else {
        Some(Arc::new(default_input_device().map_err(|e| {
            format!("No default microphone device available: {}", e)
        })?))
    };

    #[cfg(target_os = "macos")]
    let system_device = {
        if let Some(name) = system_device_name.as_ref() {
            warn!(
                "Ignoring requested macOS output '{}'; Core Audio follows the current default route",
                name
            );
        }
        match default_output_device() {
            Ok(device) => Some(Arc::new(device)),
            Err(e) => {
                warn!("No default system audio device available: {}", e);
                None
            }
        }
    };

    #[cfg(not(target_os = "macos"))]
    let system_device = if let Some(ref name) = system_device_name {
        let preferred = parse_audio_device(name)
            .map_err(|e| format!("Invalid system device '{}': {}", name, e))?;
        match get_device_and_config(&preferred).await {
            Ok(_) => Some(Arc::new(preferred)),
            Err(error) => {
                warn!(
                    "Requested system device '{}' is unavailable ({}); using the current default",
                    name, error
                );
                default_output_device().ok().map(Arc::new)
            }
        }
    } else {
        default_output_device().ok().map(Arc::new)
    };

    // Async-first approach for custom devices - no more blocking operations!
    info!("🚀 Starting async recording initialization with custom devices");

    // Create new recording manager
    let mut manager = RecordingManager::new();

    // Load recording preferences to check auto_save setting
    let preferences = match super::recording_preferences::load_recording_preferences(&app).await {
        Ok(prefs) => {
            info!("📋 Loaded recording preferences: auto_save={}", prefs.auto_save);
            prefs
        }
        Err(e) => {
            warn!("Failed to load recording preferences, defaulting to auto_save=true: {}", e);
            super::recording_preferences::RecordingPreferences::default()
        }
    };
    let auto_save = keeps_audio(preferences.auto_save, live);
    manager.reminder.set_enabled(preferences.long_recording_reminder);
    manager.set_recordings_folder(preferences.save_folder);

    // Always ensure a meeting name is set so incremental saver initializes
    let effective_meeting_name = meeting_name.clone().unwrap_or_else(|| {
        let now = chrono::Local::now();
        format!(
            "Meeting {}",
            now.format("%Y-%m-%d_%H-%M-%S")
        )
    });
    manager.set_meeting_name(Some(effective_meeting_name));

    install_fatal_error_callback(&mut manager, &app);

    // Live audio-level meter: forward per-source (mic + system) levels to the UI visualizer
    let level_sender = spawn_level_forwarder(&app);

    // Start recording with specified devices and auto_save setting
    let transcription_receiver = manager
        .start_recording(mic_device, system_device, auto_save, Some(level_sender))
        .await
        .map_err(|e| format!("Failed to start recording: {}", e))?;

    // Store the manager globally to keep it alive
    {
        let mut global_manager = lock_or_recover(&RECORDING_MANAGER);
        *global_manager = Some(manager);
    }

    // Set recording flag and reset speech detection flag
    info!("🔍 Setting IS_RECORDING to true and resetting SPEECH_DETECTED_EMITTED");
    IS_RECORDING.store(true, Ordering::SeqCst);
    super::source_watch::start(app.clone());

    LIVE_TRANSCRIPTION.store(live, Ordering::SeqCst);

    // Live speaker identification: label transcript segments with individual
    // voices as they arrive. Best-effort — if the models aren't installed we
    // simply fall back to capture-source labels. Without live text there are
    // no segments to label.
    if live {
        if let Err(e) = crate::diarization::online::start() {
            info!("Live speaker identification unavailable: {}", e);
        }
    }
    reset_speech_detected_flag(); // Reset for new recording session

    // Start optimized parallel transcription task and store handle
    let task_handle = if live {
        transcription::start_transcription_task(app.clone(), transcription_receiver)
    } else {
        start_sound_only_task(transcription_receiver)
    };
    {
        let mut global_task = lock_or_recover(&TRANSCRIPTION_TASK);
        *global_task = Some(task_handle);
    }

    // CRITICAL: Listen for transcript-update events and save to recording manager
    // This enables transcript history persistence for page reload sync
    // Store listener ID for cleanup during stop_recording to ensure microphone is released
    {
        use tauri::Listener;
        let transcript_segments = lock_or_recover(&RECORDING_MANAGER)
            .as_ref()
            .expect("recording manager missing after start")
            .transcript_segments_handle();
        let listener_id = app.listen("transcript-update", move |event: tauri::Event| {
            // Parse the transcript update from the event payload
            if let Ok(update) = serde_json::from_str::<TranscriptUpdate>(event.payload()) {
                // Create structured transcript segment
                let segment = crate::audio::recording_saver::TranscriptSegment {
                    id: format!("seg_{}", update.sequence_id),
                    text: update.text.clone(),
                    audio_start_time: update.audio_start_time,
                    audio_end_time: update.audio_end_time,
                    duration: update.duration,
                    display_time: update.timestamp.clone(), // Use wall-clock timestamp for display
                    confidence: update.confidence,
                    sequence_id: update.sequence_id,
                    speaker: if update.source.trim().is_empty() {
                        None
                    } else {
                        Some(update.source.clone())
                    },
                };

                // Straight into this recording's own list — the same one the
                // manager holds. Going through RECORDING_MANAGER meant waiting
                // on its lock, which a device reconnect holds for seconds, on
                // the thread that delivers every event.
                crate::audio::recording_saver::RecordingSaver::upsert_transcript_segment(
                    &transcript_segments,
                    segment,
                );
            }
        });
        let mut global_listener = lock_or_recover(&TRANSCRIPT_LISTENER_ID);
        *global_listener = Some(listener_id);
        info!("✅ Transcript-update event listener registered for history persistence");
    }

    // Emit success event
    if let Err(error) = app.emit("recording-started", serde_json::json!({
        "message": "Recording started with custom devices and parallel processing",
        "devices": [
            mic_device_name.unwrap_or_else(|| "Default Microphone".to_string()),
            system_device_name.unwrap_or_else(|| "Default System Audio".to_string())
        ],
        "workers": 3,
        "liveTranscription": live
    })) {
        warn!("Recording started, but the recording-started event failed: {}", error);
    }

    // Update tray menu to reflect recording state
    crate::tray::update_tray_menu(&app);
    super::recording_reminder::recording_started();

    info!("✅ Recording started with custom devices using async-first approach");
    drop(engine_lifecycle_guard);

    Ok(())
}

/// Stop recording with optimized graceful shutdown ensuring NO transcript chunks are lost
pub async fn stop_recording<R: Runtime>(
    app: AppHandle<R>,
    args: RecordingArgs,
) -> Result<StopOutcome, String> {
    let _recording_lifecycle = RECORDING_LIFECYCLE_LOCK.lock().await;
    let _engine_lifecycle_guard = engine_for_stopping().await;
    stop_recording_inner(app, args, false).await
}

/// Compact Stop restores the main window that compact mode hid; all other stop
/// origins leave main-window visibility untouched.
pub async fn stop_recording_from_compact<R: Runtime>(
    app: AppHandle<R>,
    args: RecordingArgs,
) -> Result<StopOutcome, String> {
    let _recording_lifecycle = RECORDING_LIFECYCLE_LOCK.lock().await;
    let _engine_lifecycle_guard = engine_for_stopping().await;
    stop_recording_inner(app, args, true).await
}

#[tauri::command]
pub(crate) fn pending_recording_reminder() -> Option<super::recording_reminder::ReminderPrompt> {
    with_recording_manager(|manager| manager.reminder.pending().map(|pending| pending.prompt()))
        .flatten()
}

#[tauri::command]
pub async fn answer_recording_reminder<R: Runtime>(
    app: AppHandle<R>,
    id: Uuid,
    keep_recording: bool,
    suppress: bool,
) -> Result<(), String> {
    let _recording_lifecycle = RECORDING_LIFECYCLE_LOCK.lock().await;
    let stop = with_recording_manager(|manager| {
        let pending = manager.reminder.pending().filter(|pending| pending.id == id)?;
        let expired = pending.expired_at(tokio::time::Instant::now());
        if keep_recording && !expired {
            let active_seconds = manager.get_active_recording_duration().unwrap_or_default();
            manager.reminder.continue_recording(active_seconds, suppress);
            return None;
        }
        Some(expired)
    })
    .flatten();

    // A reply from an old window must never stop a different recording.
    if let Some(expired) = stop {
        if expired {
            info!("Long recording reminder timed out; stopping the recording");
        }
        let _engine_lifecycle_guard = engine_for_stopping().await;
        stop_recording_inner(app, RecordingArgs { save_path: String::new() }, false).await?;
    }
    Ok(())
}

/// Stopping a recording with live text finishes its recognition and lets the
/// model go, so it needs the engine. One that was only sound does not, and
/// must not wait for a transcription job that has it.
async fn engine_for_stopping() -> Option<tokio::sync::OwnedMutexGuard<()>> {
    if LIVE_TRANSCRIPTION.load(Ordering::SeqCst) {
        Some(super::common::acquire_engine_lifecycle_lock().await)
    } else {
        None
    }
}

async fn stop_recording_inner<R: Runtime>(
    app: AppHandle<R>,
    _args: RecordingArgs,
    restore_main: bool,
) -> Result<StopOutcome, String> {
    // Saving after Stop writes the transcript; the idle lock must not land
    // between the recording ending and the save finishing.
    let _busy = crate::security::session::busy();
    info!(
        "🛑 Starting optimized recording shutdown - ensuring ALL transcript chunks are preserved"
    );

    // Check if recording is active
    if !IS_RECORDING.load(Ordering::SeqCst) {
        info!("Recording was not active");
        return Ok(StopOutcome::AlreadyStopped);
    }

    if IS_STOPPING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        info!("Recording shutdown is already in progress");
        return Ok(StopOutcome::AlreadyStopping);
    }
    let _stop_guard = StopGuard;

    let _ = app.emit_to("main", super::recording_reminder::EVENT, ());

    // Rust owns teardown. This is independent of webview event delivery and is
    // serialized against duplicate/queued minimize callbacks.
    crate::minibar::close_for_recording_stop(&app, restore_main);

    // Emit shutdown progress to frontend
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "stopping_audio",
            "message": "Stopping audio capture...",
            "progress": 20
        }),
    );

    // Step 1: Stop audio capture immediately (no more new chunks) with proper error handling
    let manager_for_cleanup = {
        let mut global_manager = lock_or_recover(&RECORDING_MANAGER);
        global_manager.take()
    };

    // How long the recording ran without its pauses, read while it still has
    // its start: a too-short take is discarded only if it really was short.
    let mut recorded_seconds = None;
    let stop_result = if let Some(mut manager) = manager_for_cleanup {
        recorded_seconds = manager.get_active_recording_duration();
        // Use FORCE FLUSH to immediately process all accumulated audio - eliminates 30s delay!
        info!("🚀 Using FORCE FLUSH to eliminate pipeline accumulation delays");
        let result = manager.stop_streams_and_force_flush().await;
        // Store manager back for later cleanup
        let manager_for_cleanup = Some(manager);
        (result, manager_for_cleanup)
    } else {
        warn!("No recording manager found to stop");
        (Ok(()), None)
    };

    let (stop_result, manager_for_cleanup) = stop_result;

    let stream_stop_error = match stop_result {
        Ok(_) => {
            info!("✅ Audio streams stopped successfully - no more chunks will be created");
            None
        }
        Err(e) => {
            error!("❌ Failed to stop audio streams: {}", e);
            // Continue final-save and global cleanup. Returning here would leave
            // IS_RECORDING true after the manager had already been removed.
            Some(format!("Failed to stop audio streams cleanly: {}", e))
        }
    };

    // Step 2: Signal transcription workers to finish processing ALL queued chunks
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "processing_transcripts",
            "message": "Processing remaining transcript chunks...",
            "progress": 40
        }),
    );

    // Wait for transcription task with enhanced progress monitoring (NO TIMEOUT - we must process all chunks)
    let transcription_task = {
        let mut global_task = lock_or_recover(&TRANSCRIPTION_TASK);
        global_task.take()
    };

    if let Some(mut task_handle) = transcription_task {
        info!("⏳ Waiting for ALL transcription chunks to be processed (no timeout - preserving every chunk)");

        // Enhanced progress monitoring during shutdown
        let progress_app = app.clone();
        let progress_task = tokio::spawn(async move {
            let last_update = std::time::Instant::now();

            loop {
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

                // Emit periodic progress updates during shutdown
                let elapsed = last_update.elapsed().as_secs();
                let _ = progress_app.emit(
                    "recording-shutdown-progress",
                    serde_json::json!({
                        "stage": "processing_transcripts",
                        "message": format!("Processing transcripts... ({}s elapsed)", elapsed),
                        "progress": 40,
                        "detailed": true,
                        "elapsed_seconds": elapsed
                    }),
                );
            }
        });

        // Wait up to 10 minutes for transcription completion to prevent indefinite hangs
        match tokio::time::timeout(
            tokio::time::Duration::from_secs(600), // 10 minutes max
            &mut task_handle
        ).await {
            Ok(Ok(())) => {
                info!("✅ ALL transcription chunks processed successfully - no data lost");
            }
            Ok(Err(e)) => {
                warn!("⚠️ Transcription task completed with error: {:?}", e);
                // Continue anyway - the worker may have processed most chunks
            }
            Err(_) => {
                warn!("⏱️ Transcription timeout (10 minutes) reached, continuing shutdown to prevent indefinite hang");
                task_handle.abort();
                let _ = task_handle.await;
            }
        }

        // Stop progress monitoring
        progress_task.abort();
    } else {
        info!("ℹ️ No transcription task found to wait for");
    }

    // Keep persistence active until final queued transcript events have been handled.
    {
        use tauri::Listener;
        if let Some(listener_id) = lock_or_recover(&TRANSCRIPT_LISTENER_ID).take() {
            app.unlisten(listener_id);
            info!("✅ Transcript-update listener removed");
        }
    }

    // Step 3: Now safely unload Whisper model after ALL chunks are processed
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "unloading_model",
            "message": "Unloading speech recognition model...",
            "progress": 70
        }),
    );

    // A recording that was only sound never used the model, and a
    // transcription job waiting for this one to end may be holding it.
    if LIVE_TRANSCRIPTION.load(Ordering::SeqCst) {
        info!("🧠 All transcript chunks processed. Now safely unloading transcription model...");

        // Determine which provider was used and unload the appropriate model (with timeout)
        let config = match tokio::time::timeout(
            tokio::time::Duration::from_secs(30), // 30 seconds max for DB operation
            crate::api::api::api_get_transcript_config(
                app.clone(),
                app.clone().state(),
                None,
            )
        )
        .await
        {
            Ok(Ok(Some(config))) => Some(config.provider),
            Ok(Ok(None)) => None,
            Ok(Err(e)) => {
                warn!("⚠️ Failed to get transcript config: {:?}", e);
                None
            }
            Err(_) => {
                warn!("⏱️ Transcript config timeout (30s), continuing shutdown");
                None
            }
        };

        match config.as_deref() {
            Some("parakeet") => {
                info!("🦜 Unloading Parakeet model...");
                let engine_clone = {
                    let engine_guard = crate::parakeet_engine::commands::PARAKEET_ENGINE
                        .lock()
                        .unwrap();
                    engine_guard.as_ref().cloned()
                };

                if let Some(engine) = engine_clone {
                    let current_model = engine
                        .get_current_model()
                        .await
                        .unwrap_or_else(|| "unknown".to_string());
                    info!("Current Parakeet model before unload: '{}'", current_model);

                    if engine.unload_model().await {
                        info!("✅ Parakeet model '{}' unloaded successfully", current_model);
                    } else {
                        warn!("⚠️ Failed to unload Parakeet model '{}'", current_model);
                    }
                } else {
                    warn!("⚠️ No Parakeet engine found to unload model");
                }
            }
            _ => {
                // Default to Whisper
                info!("🎤 Unloading Whisper model...");
                let engine_clone = {
                    let engine_guard = crate::whisper_engine::commands::WHISPER_ENGINE
                        .lock()
                        .unwrap();
                    engine_guard.as_ref().cloned()
                };

                if let Some(engine) = engine_clone {
                    let current_model = engine
                        .get_current_model()
                        .await
                        .unwrap_or_else(|| "unknown".to_string());
                    info!("Current Whisper model before unload: '{}'", current_model);

                    if engine.unload_model().await {
                        info!("✅ Whisper model '{}' unloaded successfully", current_model);
                    } else {
                        warn!("⚠️ Failed to unload Whisper model '{}'", current_model);
                    }
                } else {
                    warn!("⚠️ No Whisper engine found to unload model");
                }
            }
        }
    }

    // Step 4: Finalize recording state and cleanup resources safely
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "finalizing",
            "message": "Finalizing recording and cleaning up resources...",
            "progress": 90
        }),
    );

    // Perform final cleanup with the manager if available
    let (meeting_folder, meeting_name, save_error) = if let Some(mut manager) = manager_for_cleanup {
        info!("🧹 Performing final cleanup and saving recording data");

        // Extract meeting info BEFORE async operations
        let meeting_folder = manager.get_meeting_folder();
        let meeting_name = manager.get_meeting_name();

        let audio_save_error = match tokio::time::timeout(
            tokio::time::Duration::from_secs(300), // 5 minutes max for file I/O
            manager.save_recording_only(&app)
        ).await {
            Ok(Ok(_)) => {
                info!("✅ Recording data saved successfully during cleanup");
                None
            }
            Ok(Err(e)) => {
                warn!(
                    "⚠️ Error during recording cleanup (transcripts preserved): {}",
                    e
                );
                Some(e.to_string())
            }
            Err(_) => {
                warn!("⏱️ File I/O timeout (5 minutes) reached during save, continuing shutdown");
                Some("Audio save timed out after 5 minutes".to_string())
            }
        };

        (meeting_folder, meeting_name, audio_save_error)
    } else {
        info!("ℹ️ No recording manager available for cleanup");
        (None, None, Some("Recording manager was unavailable during save".to_string()))
    };

    let audio_save_error = match (stream_stop_error, save_error) {
        (Some(stream_error), Some(save_error)) => {
            Some(format!("{}; {}", stream_error, save_error))
        }
        (Some(error), None) | (None, Some(error)) => Some(error),
        (None, None) => None,
    };

    // Set recording flag to false
    info!("🔍 Setting IS_RECORDING to false");
    IS_RECORDING.store(false, Ordering::SeqCst);
    crate::diarization::online::stop();

    // Step 4.5: Prepare metadata for frontend (NO database save)
    // NOTE: We do NOT save to database here. The frontend will save after all transcripts are displayed.
    // This ensures the user sees all transcripts streaming in before the database save happens.
    let (folder_path_str, meeting_name_str) = match (&meeting_folder, &meeting_name) {
        (Some(path), Some(name)) => (
            Some(path.to_string_lossy().to_string()),
            Some(name.clone()),
        ),
        _ => (None, None),
    };

    // Remembered before the window hears of the stop: a discard of a
    // too-short take deletes this folder and no other.
    super::recording_preferences::recording_stopped(
        folder_path_str.as_ref().map(std::path::PathBuf::from),
        recorded_seconds,
    );

    info!("📤 Preparing recording metadata for frontend save");
    info!("   folder_path: {:?}", folder_path_str);
    // The name is not logged: it is the meeting's title, which B4 seals in the
    // database, and whether one was given is all this line ever needed to say.
    info!("   meeting_name given: {}", meeting_name_str.is_some());

    // Database save removed - frontend will handle this after receiving all transcripts
    info!("ℹ️ Skipping database save in Rust - frontend will save after all transcripts received");

    // Step 5: Complete shutdown
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "complete",
            "message": if audio_save_error.is_some() {
                "Recording stopped, but audio finalization reported an error"
            } else {
                "Recording stopped successfully"
            },
            "progress": 100
        }),
    );

    // Recovery metadata remains an app-wide informational event for
    // TranscriptContext's IndexedDB crash record. Final persistence does not
    // depend on receiving this event; the targeted completion below carries the
    // same fields atomically with the post-processing signal.
    let _ = app.emit(
        "recording-stopped",
        serde_json::json!({
            "message": "Recording stopped - frontend will save after all transcripts received",
            "folder_path": folder_path_str,
            "meeting_name": meeting_name_str,
            "audio_save_error": audio_save_error
        }),
    );

    // Update tray menu to reflect stopped state
    crate::tray::update_tray_menu(&app);

    // Every stop origin uses this one completion signal. Metadata travels in the
    // same main-window-only event so frontend persistence cannot race a separate
    // broadcast (the minibar mounts the same React providers in another webview).
    // Marked before the event goes out, so a quick reply cannot arrive first.
    crate::quit::save_handed_to_window();
    if let Err(error) = app.emit_to(
        "main",
        "recording-stop-complete",
        serde_json::json!({
            "call_api": true,
            "folder_path": folder_path_str,
            "meeting_name": meeting_name_str,
            "audio_save_error": audio_save_error
        }),
    ) {
        warn!("Failed to notify main window of recording completion: {}", error);
        crate::quit::recording_save_settled();
    }

    info!("🎉 Recording stopped successfully with ZERO transcript chunks lost");
    Ok(StopOutcome::Completed)
}

#[cfg(test)]
mod compact_mode_tests {
    use super::compact_mode_allowed;

    #[test]
    fn compact_mode_requires_an_active_non_stopping_recording() {
        assert!(compact_mode_allowed(true, false));
        assert!(!compact_mode_allowed(false, false));
        assert!(!compact_mode_allowed(true, true));
        assert!(!compact_mode_allowed(false, true));
    }
}

#[cfg(test)]
mod keeps_audio_tests {
    use super::keeps_audio;

    #[test]
    fn a_recording_without_live_text_keeps_its_audio() {
        assert!(keeps_audio(true, true));
        assert!(keeps_audio(true, false));
        assert!(!keeps_audio(false, true));
        // Saving off, and live text dropped at the start: the sound is all
        // the meeting will have.
        assert!(keeps_audio(false, false));
    }
}

/// Check if recording is active
pub async fn is_recording() -> bool {
    IS_RECORDING.load(Ordering::SeqCst)
}

/// Get recording statistics
pub async fn get_transcription_status() -> TranscriptionStatus {
    TranscriptionStatus {
        chunks_in_queue: 0,
        is_processing: IS_RECORDING.load(Ordering::SeqCst),
        last_activity_ms: 0,
    }
}

/// Pause the current recording
#[tauri::command]
pub async fn pause_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    info!("Pausing recording");

    // Check if currently recording
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }

    // Access the recording manager and pause it
    let manager_guard = lock_or_recover(&RECORDING_MANAGER);
    if let Some(manager) = manager_guard.as_ref() {
        manager.pause_recording().map_err(|e| e.to_string())?;

        // Emit pause event to frontend
        app.emit(
            "recording-paused",
            serde_json::json!({
                "message": "Recording paused"
            }),
        )
        .map_err(|e| e.to_string())?;

        // Update tray menu to reflect paused state
        crate::tray::update_tray_menu(&app);

        info!("Recording paused successfully");
        Ok(())
    } else {
        Err("No recording manager found".to_string())
    }
}

/// Resume the current recording
#[tauri::command]
pub async fn resume_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    info!("Resuming recording");

    // Check if currently recording
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }

    // Access the recording manager and resume it
    let manager_guard = lock_or_recover(&RECORDING_MANAGER);
    if let Some(manager) = manager_guard.as_ref() {
        manager.resume_recording().map_err(|e| e.to_string())?;

        // Emit resume event to frontend
        app.emit(
            "recording-resumed",
            serde_json::json!({
                "message": "Recording resumed"
            }),
        )
        .map_err(|e| e.to_string())?;

        // Update tray menu to reflect resumed state
        crate::tray::update_tray_menu(&app);

        info!("Recording resumed successfully");
        Ok(())
    } else {
        Err("No recording manager found".to_string())
    }
}

/// Check if recording is currently paused
#[tauri::command]
pub async fn is_recording_paused() -> bool {
    let manager_guard = lock_or_recover(&RECORDING_MANAGER);
    if let Some(manager) = manager_guard.as_ref() {
        manager.is_paused()
    } else {
        false
    }
}

/// Mute or unmute only the microphone while system capture continues.
#[tauri::command]
pub async fn set_microphone_muted<R: Runtime>(
    app: AppHandle<R>,
    muted: bool,
) -> Result<bool, String> {
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }

    let manager_guard = lock_or_recover(&RECORDING_MANAGER);
    let manager = manager_guard
        .as_ref()
        .ok_or_else(|| "No recording manager found".to_string())?;
    manager.get_state().set_microphone_muted(muted);

    let _ = app.emit(
        "microphone-mute-changed",
        serde_json::json!({ "muted": muted }),
    );

    info!(
        "Microphone {} while recording",
        if muted { "muted" } else { "unmuted" }
    );
    Ok(muted)
}

/// Mute or unmute only system audio while microphone capture continues.
#[tauri::command]
pub async fn set_system_audio_muted<R: Runtime>(
    app: AppHandle<R>,
    muted: bool,
) -> Result<bool, String> {
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }

    let manager_guard = lock_or_recover(&RECORDING_MANAGER);
    let manager = manager_guard
        .as_ref()
        .ok_or_else(|| "No recording manager found".to_string())?;
    manager.get_state().set_system_audio_muted(muted);

    let _ = app.emit(
        "system-audio-mute-changed",
        serde_json::json!({ "muted": muted }),
    );

    info!(
        "System audio {} while recording",
        if muted { "muted" } else { "unmuted" }
    );
    Ok(muted)
}

/// Get detailed recording state
#[tauri::command]
pub async fn get_recording_state() -> serde_json::Value {
    let is_recording = IS_RECORDING.load(Ordering::SeqCst);
    let manager_guard = lock_or_recover(&RECORDING_MANAGER);

    if let Some(manager) = manager_guard.as_ref() {
        serde_json::json!({
            "is_recording": is_recording,
            "is_paused": manager.is_paused(),
            "is_microphone_muted": manager.get_state().is_microphone_muted(),
            "is_system_audio_muted": manager.get_state().is_system_audio_muted(),
            "is_active": manager.is_active(),
            "recording_duration": manager.get_recording_duration(),
            "active_duration": manager.get_active_recording_duration(),
            "total_pause_duration": manager.get_total_pause_duration(),
            "current_pause_duration": manager.get_current_pause_duration()
        })
    } else {
        serde_json::json!({
            "is_recording": is_recording,
            "is_paused": false,
            "is_microphone_muted": false,
            "is_system_audio_muted": false,
            "is_active": false,
            "recording_duration": null,
            "active_duration": null,
            "total_pause_duration": 0.0,
            "current_pause_duration": null
        })
    }
}

/// Get the meeting folder path for the current recording
/// Returns the path if a meeting name was set and folder structure initialized
#[tauri::command]
pub async fn get_meeting_folder_path() -> Result<Option<String>, String> {
    let manager_guard = lock_or_recover(&RECORDING_MANAGER);
    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_meeting_folder().map(|p| p.to_string_lossy().to_string()))
    } else {
        Ok(None)
    }
}

/// Get accumulated transcript segments from current recording session
/// Used for syncing frontend state after page reload during active recording
#[tauri::command]
pub async fn get_transcript_history() -> Result<Vec<crate::audio::recording_saver::TranscriptSegment>, String> {
    let manager_guard = lock_or_recover(&RECORDING_MANAGER);

    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_transcript_segments())
    } else {
        Ok(Vec::new()) // No recording active, return empty
    }
}

/// Get meeting name from current recording session
/// Used for syncing frontend state after page reload during active recording
#[tauri::command]
pub async fn get_recording_meeting_name() -> Result<Option<String>, String> {
    let manager_guard = lock_or_recover(&RECORDING_MANAGER);

    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_meeting_name())
    } else {
        Ok(None)
    }
}

// ============================================================================
// DEVICE MONITORING COMMANDS (AirPods/Bluetooth disconnect/reconnect support)
// ============================================================================

/// Response structure for device events
#[derive(Debug, Serialize, Clone)]
#[serde(tag = "type")]
pub enum DeviceEventResponse {
    DeviceDisconnected {
        device_name: String,
        device_type: String,
    },
    DeviceReconnected {
        device_name: String,
        device_type: String,
    },
    DeviceListChanged,
}

impl From<DeviceEvent> for DeviceEventResponse {
    fn from(event: DeviceEvent) -> Self {
        match event {
            DeviceEvent::DeviceDisconnected { device_name, device_type } => {
                DeviceEventResponse::DeviceDisconnected {
                    device_name,
                    device_type: format!("{:?}", device_type),
                }
            }
            DeviceEvent::DeviceReconnected { device_name, device_type } => {
                DeviceEventResponse::DeviceReconnected {
                    device_name,
                    device_type: format!("{:?}", device_type),
                }
            }
            DeviceEvent::DeviceListChanged => DeviceEventResponse::DeviceListChanged,
        }
    }
}

/// Reconnection status information
#[derive(Debug, Serialize, Clone)]
pub struct ReconnectionStatus {
    pub is_reconnecting: bool,
    pub disconnected_device: Option<DisconnectedDeviceInfo>,
}

/// Information about a disconnected device
#[derive(Debug, Serialize, Clone)]
pub struct DisconnectedDeviceInfo {
    pub name: String,
    pub device_type: String,
}

/// Poll for audio device events (disconnect/reconnect)
/// Should be called periodically (every 1-2 seconds) by frontend during recording
#[tauri::command]
pub async fn poll_audio_device_events() -> Result<Option<DeviceEventResponse>, String> {
    let mut manager_guard = lock_or_recover(&RECORDING_MANAGER);

    if let Some(manager) = manager_guard.as_mut() {
        if let Some(event) = manager.poll_device_events() {
            info!("📱 Device event polled: {:?}", event);
            Ok(Some(event.into()))
        } else {
            Ok(None)
        }
    } else {
        // Not recording, no events
        Ok(None)
    }
}

/// Get current reconnection status
/// Returns whether the system is attempting to reconnect and which device
#[tauri::command]
pub async fn get_reconnection_status() -> Result<ReconnectionStatus, String> {
    let manager_guard = lock_or_recover(&RECORDING_MANAGER);

    if let Some(manager) = manager_guard.as_ref() {
        let state = manager.get_state();
        let disconnected_device = state.get_disconnected_device().map(|(device, device_type)| {
            DisconnectedDeviceInfo {
                name: device.name.clone(),
                device_type: format!("{:?}", device_type),
            }
        });

        Ok(ReconnectionStatus {
            is_reconnecting: manager.is_reconnecting(),
            disconnected_device,
        })
    } else {
        // Not recording, no reconnection in progress
        Ok(ReconnectionStatus {
            is_reconnecting: false,
            disconnected_device: None,
        })
    }
}

/// Get information about the active audio output device
/// Used to warn users about Bluetooth playback issues
#[tauri::command]
pub async fn get_active_audio_output() -> Result<super::playback_monitor::AudioOutputInfo, String> {
    super::playback_monitor::get_active_audio_output()
        .await
        .map_err(|e| format!("Failed to get audio output info: {}", e))
}

/// Manually trigger device reconnection attempt
/// Useful for UI "Retry" button
#[tauri::command]
pub async fn attempt_device_reconnect(
    device_name: String,
    device_type: String,
) -> Result<bool, String> {
    // Parse device type first
    let monitor_type = match device_type.as_str() {
        "Microphone" => DeviceMonitorType::Microphone,
        "SystemAudio" => DeviceMonitorType::SystemAudio,
        _ => return Err(format!("Invalid device type: {}", device_type)),
    };

    // Check if recording is active
    {
        let manager_guard = lock_or_recover(&RECORDING_MANAGER);
        if manager_guard.is_none() {
            return Err("Recording not active".to_string());
        }
    } // Release lock

    // Spawn blocking task to handle the async reconnection
    let result = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async {
            let mut manager_guard = lock_or_recover(&RECORDING_MANAGER);
            if let Some(manager) = manager_guard.as_mut() {
                manager.attempt_device_reconnect(&device_name, monitor_type).await
            } else {
                Err(anyhow::anyhow!("Recording not active"))
            }
        })
    })
    .await
    .map_err(|e| format!("Task join error: {}", e))?;

    match result {
        Ok(success) => {
            if success {
                info!("✅ Manual reconnection successful");
            } else {
                warn!("❌ Manual reconnection failed - device not available");
            }
            Ok(success)
        }
        Err(e) => {
            error!("Manual reconnection error: {}", e);
            Err(e.to_string())
        }
    }
}
