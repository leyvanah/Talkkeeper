// src/audio/mod.rs
pub mod archive_encryption;
pub mod audio_processing;
pub mod decoder;
pub mod echo_cancel;
pub mod echo_filter;
// Telling the owner apart from the speakers with a second microphone stream
// that is read but never recorded.
pub mod echo_offline;
pub mod own_speech;
// Keeping what that detector answered, so a later pass over the stored audio
// reaches the same verdict the live one did.
pub mod own_speech_record;
// When each word of a transcript was said, as the recognizers report it.
pub mod word_timing;
pub mod encode;
pub mod encrypted_audio;
pub mod ffmpeg;
pub mod vad;
pub mod streaming_encoder;
pub mod working_track;

// Modularized device management
pub mod devices;
pub mod capture;
pub mod permissions;

// NEW: Device detection and diagnostics for adaptive buffering
pub mod device_detection;
pub mod diagnostics;
pub mod ffmpeg_mixer;  // NEW: FFmpeg-style adaptive audio mixer

// New simplified audio system
pub mod recording_state;
pub mod pipeline;
pub mod stream;
pub mod recording_manager;
pub mod recording_commands;
pub(crate) mod recording_reminder;
pub mod source_watch;
pub mod recording_preferences;
pub mod recording_protocol;
pub mod recording_saver;
pub mod checkpoint_recovery;  // Recovering a recording that was interrupted
pub mod level_monitor;
pub mod simple_level_monitor;
pub mod buffer_pool;
pub mod post_processor;
pub mod hardware_detector;
pub mod async_logger;
pub mod batch_processor;
pub mod system_detector;
pub mod system_audio_commands;
pub mod device_monitor;  // NEW: Device disconnect/reconnect monitoring
pub mod playback_monitor; // NEW: Playback device detection for BT warnings

// Transcription module (provider abstraction, engine management, worker pool)
pub mod transcription;

// Shared utilities for import and retranscription
pub(crate) mod common;

// Shared constants
pub mod constants;

// Retranscription module (re-process stored audio with different settings)
pub mod retranscription;
pub mod transcript_journal;
pub mod orphan_recordings;

// Import module (import external audio files as new meetings)
pub mod import;

pub use devices::{
    default_input_device, default_output_device, get_device_and_config, list_audio_devices,
    parse_audio_device, trigger_audio_permission,
    AudioDevice, AudioTranscriptionEngine, DeviceControl, DeviceType,
    LAST_AUDIO_CAPTURE,
};

// Export system audio capture functionality
pub use capture::{
    SystemAudioCapture, SystemAudioStream,
    start_system_audio_capture, list_system_audio_devices,
    check_system_audio_permissions
};

// Export system audio detection functionality
pub use system_detector::{
    SystemAudioDetector, SystemAudioEvent, SystemAudioCallback,
    new_system_audio_callback
};

// Export system audio commands
pub use system_audio_commands::{
    start_system_audio_capture_command, list_system_audio_devices_command,
    check_system_audio_permissions_command, start_system_audio_monitoring,
    stop_system_audio_monitoring, get_system_audio_monitoring_status,
    init_system_audio_state
};

// Export new simplified components
pub use recording_state::{RecordingState, AudioChunk, ProcessedAudioChunk, AudioError, DeviceType as RecordingDeviceType};
pub use pipeline::{AudioPipelineManager};
pub use stream::{AudioStreamManager};
pub use recording_manager::{RecordingManager};
pub use recording_commands::{
    start_recording, start_recording_with_devices, stop_recording,
    is_recording, get_transcription_status, RecordingArgs, TranscriptionStatus, TranscriptUpdate
};
pub use recording_preferences::{
    RecordingPreferences, get_default_recordings_folder
};
pub use recording_saver::RecordingSaver;
pub use level_monitor::{AudioLevelMonitor, AudioLevelData, AudioLevelUpdate};
pub use buffer_pool::{AudioBufferPool, PooledBuffer};
pub use post_processor::{PostProcessor, PostProcessRequest, PostProcessResponse};
pub use hardware_detector::{HardwareProfile, AdaptiveWhisperConfig, PerformanceTier, GpuType};
pub use encode::{
    encode_single_audio, AudioInput
};
pub use device_monitor::{AudioDeviceMonitor, DeviceEvent, DeviceMonitorType};

// Export device detection and diagnostics
pub use device_detection::{InputDeviceKind, calculate_buffer_timeout};
pub use diagnostics::{
    log_device_capabilities, log_detection_summary, log_buffer_health,
    log_mixer_status, log_performance_summary
};

// Export FFmpeg mixer
pub use ffmpeg_mixer::{FFmpegAudioMixer, BufferStats, RNNOISE_APPLY_ENABLED};

pub use vad::{extract_speech_16k};

// The 16 kHz working track written alongside the recording
pub use working_track::{find_working_track, WorkingTrack, WORKING_SAMPLE_RATE};

// Export decoder for retranscription
pub use decoder::{decode_audio_file, DecodedAudio};

// Export audio constants
pub use constants::AUDIO_EXTENSIONS;

