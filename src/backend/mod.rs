pub mod native_still;
pub mod obs;
pub mod obs_setup;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::broadcast;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendStatus {
    Disconnected,
    Connecting,
    Ready {
        replay_active: bool,
        recording_active: bool,
    },
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    StatusChanged(BackendStatus),
    ReplaySaved { path: PathBuf },
    RecordingStopped { path: PathBuf },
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
    async fn stop(&mut self) -> Result<(), BackendError>;
    async fn status(&self) -> BackendStatus;

    async fn set_replay_buffer(&mut self, enabled: bool) -> Result<(), BackendError>;
    async fn save_replay(&mut self) -> Result<(), BackendError>;

    async fn start_recording(&mut self) -> Result<(), BackendError>;
    async fn stop_recording(&mut self) -> Result<(), BackendError>;

    async fn take_screenshot(&mut self, target_path: &Path) -> Result<PathBuf, BackendError>;

    fn subscribe_events(&self) -> broadcast::Receiver<BackendEvent>;
}
