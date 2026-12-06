use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime, UserAttentionType};
use tokio::{sync::Notify, time::Instant};
use uuid::Uuid;

use super::recording_commands::{
    answer_recording_reminder, can_enter_compact_mode, recording_lifecycle, with_recording_manager,
};

const REMINDER_INTERVAL: Duration = Duration::from_secs(2 * 60 * 60);
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const EVENT: &str = "recording-reminder-changed";
static RECORDING_STARTED: Notify = Notify::const_new();

pub(super) struct RecordingReminder {
    enabled: bool,
    next_at: Option<f64>,
    pending: Option<PendingReminder>,
}

#[derive(Clone, Copy)]
pub(super) struct PendingReminder {
    pub(super) id: Uuid,
    deadline: Instant,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReminderPrompt {
    id: Uuid,
    remaining_ms: u64,
}

impl PendingReminder {
    pub(super) fn expired_at(self, now: Instant) -> bool {
        now >= self.deadline
    }

    pub(super) fn prompt(self) -> ReminderPrompt {
        ReminderPrompt {
            id: self.id,
            remaining_ms: self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64,
        }
    }
}

impl RecordingReminder {
    pub(super) fn new() -> Self {
        Self {
            enabled: true,
            next_at: Some(REMINDER_INTERVAL.as_secs_f64()),
            pending: None,
        }
    }

    pub(super) fn set_enabled(&mut self, enabled: bool) -> bool {
        self.enabled = enabled;
        !enabled && self.pending.take().is_some()
    }

    pub(super) fn pending(&self) -> Option<PendingReminder> {
        self.pending
    }

    fn prompt_if_due(&mut self, active_seconds: f64) -> Option<PendingReminder> {
        if !self.enabled
            || self.pending.is_some()
            || !self.next_at.is_some_and(|due| active_seconds >= due)
        {
            return None;
        }
        let pending = PendingReminder {
            id: Uuid::new_v4(),
            deadline: Instant::now() + ANSWER_TIMEOUT,
        };
        self.pending = Some(pending);
        Some(pending)
    }

    pub(super) fn continue_recording(&mut self, active_seconds: f64, suppress: bool) {
        self.pending = None;
        self.next_at = (!suppress).then(|| active_seconds + REMINDER_INTERVAL.as_secs_f64());
    }
}

pub(super) fn recording_started() {
    RECORDING_STARTED.notify_one();
}

pub(super) async fn apply_setting<R: Runtime>(app: &AppHandle<R>, enabled: bool) {
    let _lifecycle = recording_lifecycle().await;
    if with_recording_manager(|manager| manager.reminder.set_enabled(enabled)) == Some(true) {
        let _ = app.emit_to("main", EVENT, None::<ReminderPrompt>);
    }
}

/// A hidden webview can throttle its timers. Use the same native clock as
/// the recorder, and put the monitor to sleep while there is no recording.
pub(crate) fn start_monitor<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        loop {
            RECORDING_STARTED.notified().await;
            while can_enter_compact_mode() {
                tokio::time::sleep(CHECK_INTERVAL).await;
                let _lifecycle = recording_lifecycle().await;
                let due = with_recording_manager(|manager| {
                    if manager.is_paused() {
                        return None;
                    }
                    let active_seconds = manager.get_active_recording_duration()?;
                    manager.reminder.prompt_if_due(active_seconds)
                })
                .flatten();
                let Some(pending) = due else { continue };

                if let Err(error) = crate::minibar::exit_compact_mode(app.clone()).await {
                    log::warn!(
                        "Could not close the compact bar for the recording reminder: {error}"
                    );
                }
                crate::tray::focus_main_window(&app);
                if let Some(window) = app.get_webview_window("main") {
                    if !window.is_focused().unwrap_or(false) {
                        let _ =
                            window.request_user_attention(Some(UserAttentionType::Informational));
                    }
                }
                if let Err(error) = app.emit_to("main", EVENT, pending.prompt()) {
                    log::warn!("Could not show the recording reminder: {error}");
                }
                drop(_lifecycle);

                tokio::time::sleep_until(pending.deadline).await;
                if let Err(error) =
                    answer_recording_reminder(app.clone(), pending.id, false, false).await
                {
                    log::error!(
                        "Could not stop the recording after the reminder timed out: {error}"
                    );
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_at_two_hours_and_keeps_one_question_open() {
        let mut reminder = RecordingReminder::new();
        assert!(reminder.prompt_if_due(7199.9).is_none());
        let first = reminder.prompt_if_due(7200.0).unwrap();
        assert!(reminder.prompt_if_due(14800.0).is_none());
        assert_eq!(reminder.pending().unwrap().id, first.id);
    }

    #[test]
    fn continuing_schedules_two_active_hours_from_the_answer() {
        let mut reminder = RecordingReminder::new();
        let first = reminder.prompt_if_due(7200.0).unwrap();
        reminder.continue_recording(7500.0, false);

        assert!(reminder.pending().is_none());
        assert!(reminder.prompt_if_due(14699.9).is_none());
        assert_ne!(reminder.prompt_if_due(14700.0).unwrap().id, first.id);
    }

    #[test]
    fn suppression_ends_with_the_recording() {
        let mut reminder = RecordingReminder::new();
        reminder.prompt_if_due(7200.0).unwrap();
        reminder.continue_recording(7500.0, true);

        assert!(reminder.pending().is_none());
        assert!(reminder.prompt_if_due(28_800.0).is_none());
        assert!(RecordingReminder::new().prompt_if_due(7200.0).is_some());
    }

    #[test]
    fn an_unanswered_prompt_expires_after_one_minute() {
        let pending = RecordingReminder::new().prompt_if_due(7200.0).unwrap();
        assert!(!pending.expired_at(pending.deadline - Duration::from_millis(1)));
        assert!(pending.expired_at(pending.deadline));
        assert_eq!(ANSWER_TIMEOUT, Duration::from_secs(60));
    }

    #[test]
    fn turning_the_setting_off_cancels_the_pending_timeout() {
        let mut reminder = RecordingReminder::new();
        let first = reminder.prompt_if_due(7200.0).unwrap();
        assert!(reminder.set_enabled(false));
        assert!(reminder.pending().is_none());
        assert!(reminder.prompt_if_due(7300.0).is_none());
        reminder.set_enabled(true);
        assert_ne!(reminder.prompt_if_due(7350.0).unwrap().id, first.id);
    }
}
