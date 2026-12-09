use tauri::Emitter;

use crate::capture::manifest::RecordingMarker;
use crate::capture::session::{AudioLevels, RecordingStatus};
use crate::database::media::MediaJob;
use crate::errors::Result;

/// Event names emitted to the React UI.
///
/// Keep these in sync with the listeners in `src/hooks/use-recorder.ts`.
pub mod event_names {
    pub const MEDIA_JOB_UPDATE: &str = "media-job-update";
    pub const RECORDER_STATUS: &str = "recorder-status";
    pub const RECORDING_COMPLETED: &str = "recording-completed";
    pub const RECORDER_MARKER: &str = "recorder-marker";
    pub const REQUEST_DISCARD_CONFIRMATION: &str = "request-discard-confirmation";
    pub const RECORDER_FINALIZATION_PROGRESS: &str = "recorder-finalization-progress";
    pub const RECORDER_AUDIO_LEVEL: &str = "recorder-audio-level";
    pub const LICENSE_CHANGED: &str = "license-changed";
    /// Asks the main window to run the normal start flow (config assembly +
    /// countdown + capsule) for a global-shortcut or tray start.
    pub const RECORDING_START_REQUESTED: &str = "recording-start-requested";
    /// Emitted when the user cancels during the start countdown, so the main
    /// window can confirm that nothing was captured.
    pub const RECORDING_START_CANCELLED: &str = "recording-start-cancelled";
}

/// Publishes Tauri events to the React UI.
pub struct EventPublisher<'a> {
    handle: &'a tauri::AppHandle,
}

impl<'a> EventPublisher<'a> {
    pub fn new(handle: &'a tauri::AppHandle) -> Self {
        Self { handle }
    }

    /// Broadcast an updated media job to all windows.
    pub fn media_job_update(&self, job: &MediaJob) -> Result<()> {
        self.handle
            .emit(event_names::MEDIA_JOB_UPDATE, job)
            .map_err(|e| crate::errors::InternalError::Unknown(format!("emit: {e}")).into())
    }

    /// Broadcast the current license status after activate/deactivate/refresh.
    pub fn license_changed(&self, status: &crate::licensing::LicenseStatus) -> Result<()> {
        self.handle
            .emit(event_names::LICENSE_CHANGED, status)
            .map_err(|e| {
                crate::errors::InternalError::Unknown(format!("emit license changed: {e}")).into()
            })
    }
}

/// Broadcast the current recorder status to all windows.
///
/// Used after global-shortcut, tray, and command actions so the React UI updates
/// instantly instead of waiting for the next 1s status poll. This is especially
/// important for the separate floating-controls window, which would otherwise
/// not see state changes triggered outside its own button clicks.
///
/// This is also the single choke point that keeps the tray menu in sync with
/// the recorder state. Callers must NOT hold the recorder mutex when calling:
/// the tray refresh re-acquires it briefly and the mutex is not reentrant.
pub fn emit_recorder_status(handle: &tauri::AppHandle, status: &RecordingStatus) -> Result<()> {
    let emit_result = handle
        .emit(event_names::RECORDER_STATUS, status)
        .map_err(|e| {
            crate::errors::AppError::from(crate::errors::InternalError::Unknown(format!(
                "emit recorder status: {e}"
            )))
        });
    // Refresh the tray regardless of whether any webview listener was
    // reachable; the menu must track the recorder state either way.
    crate::tray::refresh_tray_menu(handle);
    emit_result
}

/// Broadcast finalization step & percentage progress to all windows.
pub fn emit_finalization_progress(
    handle: &tauri::AppHandle,
    progress: &crate::capture::session::FinalizationProgress,
) -> Result<()> {
    handle
        .emit(event_names::RECORDER_FINALIZATION_PROGRESS, progress)
        .map_err(|e| {
            crate::errors::InternalError::Unknown(format!("emit finalization progress: {e}")).into()
        })
}

/// Broadcast the live audio levels (`{ microphone, systemAudio }` peaks,
/// `null` when unavailable) for the recording HUD meter. Targeted only to the
/// `"floating"` toolbar window so 12 Hz updates do not wake unrelated webviews.
pub fn emit_recorder_audio_level(handle: &tauri::AppHandle, levels: &AudioLevels) -> Result<()> {
    handle
        .emit_to("floating", event_names::RECORDER_AUDIO_LEVEL, levels)
        .map_err(|e| {
            crate::errors::InternalError::Unknown(format!("emit recorder audio level: {e}")).into()
        })
}

/// Ask the main window to show its discard-confirmation UI.
///
/// Destructive discard is never executed directly from the tray; the tray (or
/// any headless surface) requests confirmation and the main window's dialog
/// owns the final decision (ADR 011).
pub fn emit_request_discard_confirmation(handle: &tauri::AppHandle) -> Result<()> {
    handle
        .emit(
            event_names::REQUEST_DISCARD_CONFIRMATION,
            serde_json::json!({ "source": "tray" }),
        )
        .map_err(|e| {
            crate::errors::InternalError::Unknown(format!("emit discard confirmation request: {e}"))
                .into()
        })
}

/// Broadcast the persisted library ID after a recording finishes.
pub fn emit_recording_completed(handle: &tauri::AppHandle, recording_id: &str) -> Result<()> {
    handle
        .emit(
            event_names::RECORDING_COMPLETED,
            serde_json::json!({ "recordingId": recording_id }),
        )
        .map_err(|e| {
            crate::errors::InternalError::Unknown(format!("emit recording completed: {e}")).into()
        })
}

/// Broadcast a newly inserted marker to all windows so every surface (floating
/// toolbar, main window) reflects a live count regardless of which input path
/// created it — button click or global shortcut.
pub fn emit_recorder_marker(handle: &tauri::AppHandle, marker: &RecordingMarker) -> Result<()> {
    handle
        .emit(event_names::RECORDER_MARKER, marker)
        .map_err(|e| {
            crate::errors::InternalError::Unknown(format!("emit recorder marker: {e}")).into()
        })
}
