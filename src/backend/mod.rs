pub mod native_still;
pub mod obs;
mod obs_audio;
mod obs_audio_install;
pub mod obs_setup;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

/// Resolve an absolute executable for local AVIF encoding and capture thumbnails.
pub(crate) fn ffmpeg_path() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("ffmpeg.exe"))
        .find(|exe| exe.is_file())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackendStatus {
    Standby,
    Disconnected,
    Connecting,
    Reconnecting {
        attempt: u32,
        max_attempts: u32,
    },
    Ready {
        replay_active: bool,
        recording_active: bool,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoUpdate {
    #[default]
    Current,
    AfterRecording,
    OnConnect,
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    StatusChanged(BackendStatus),
    /// Emitted when an active backend connection drops unexpectedly (not from `stop()`).
    ConnectionLost,
    ReplaySaved {
        path: PathBuf,
    },
    RecordingStopped {
        path: PathBuf,
    },
    Error(String),
}

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("capture backend is not connected")]
    NotConnected,
    #[error("capture backend executable not found at {0}")]
    ExecutableNotFound(PathBuf),
    #[error("failed to launch capture backend: {0}")]
    LaunchFailed(String),
    #[error("backend communication error: {0}")]
    Communication(String),
    #[error("unsupported operation: {0}")]
    #[allow(dead_code)]
    Unsupported(String),
}

/// Clean boundary isolating capture-engine specifics from `core/` and `ui/`.
#[async_trait]
pub trait CaptureBackend: Send + Sync {
    async fn start(&mut self) -> Result<(), BackendError>;
    /// Stops the capture backend cleanly. If an active recording was stopped during teardown,
    /// returns its staged file path so the controller can still organize it.
    async fn stop(&mut self) -> Result<Option<PathBuf>, BackendError>;
    async fn status(&self) -> BackendStatus;

    /// Applies updated runtime configuration (e.g. Dashboard edits, Reload Config, or OBS Setup).
    async fn sync_config(&mut self, _cfg: &crate::config::Config) {}

    async fn set_replay_buffer(&mut self, enabled: bool) -> Result<(), BackendError>;
    /// Apply bitrate, replay duration and memory as a single output change.
    async fn apply_video_settings(&mut self) -> Result<VideoUpdate, BackendError>;
    async fn save_replay(&mut self) -> Result<(), BackendError>;

    async fn start_recording(&mut self) -> Result<(), BackendError>;
    async fn stop_recording(&mut self) -> Result<(), BackendError>;

    async fn take_screenshot(&mut self, target_path: &Path) -> Result<PathBuf, BackendError>;

    /// Optional advisory message if the live display HDR/SDR state differs from the running
    /// capture backend's active color space.
    fn display_color_mismatch_hint(&self, _display_hdr: bool) -> Option<String> {
        None
    }

    fn subscribe_events(&self) -> broadcast::Receiver<BackendEvent>;
}
