use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::backend::{BackendError, BackendEvent, BackendStatus, CaptureBackend};
use crate::config::ObsConfig;

/// OBS Studio backend controlled strictly through `obs-websocket` v5 (`obws`).
/// All OBS-specific flags, profile/collection isolation, and WebSocket types stay in this file.
#[allow(dead_code)]
pub struct ObsBackend {
    config: ObsConfig,
    events_tx: broadcast::Sender<BackendEvent>,
    status: BackendStatus,
}

#[allow(dead_code)]
impl ObsBackend {
    pub fn new(config: ObsConfig) -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            config,
            events_tx,
            status: BackendStatus::Disconnected,
        }
    }

    /// Builds the headless, profile-isolated OBS Studio launch arguments.
    /// Never modifies or overwrites the user's existing OBS profiles or scene collections.
    pub fn build_launch_args(&self) -> Vec<String> {
        let mut args = vec![
            "--minimize-to-tray".to_string(),
            "--disable-updater".to_string(),
            "--disable-missing-files-check".to_string(),
            "--profile".to_string(),
            self.config.profile.clone(),
            "--collection".to_string(),
            self.config.collection.clone(),
        ];
        if self.config.auto_start_replay_buffer {
            args.insert(1, "--startreplaybuffer".to_string());
        }
        args
    }
}

#[async_trait]
impl CaptureBackend for ObsBackend {
    async fn start(&mut self) -> Result<(), BackendError> {
        Err(BackendError::Unsupported(
            "ObsBackend::start will be implemented in Phase 1".to_string(),
        ))
    }

    async fn stop(&mut self) -> Result<(), BackendError> {
        self.status = BackendStatus::Disconnected;
        Ok(())
    }

    async fn status(&self) -> BackendStatus {
        self.status.clone()
    }

    async fn set_replay_buffer(&mut self, _enabled: bool) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    async fn save_replay(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    async fn start_recording(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    async fn stop_recording(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    async fn take_screenshot(&mut self, _target_path: &Path) -> Result<PathBuf, BackendError> {
        Err(BackendError::NotConnected)
    }

    fn subscribe_events(&self) -> broadcast::Receiver<BackendEvent> {
        self.events_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_args_use_isolated_profile_and_collection() {
        let backend = ObsBackend::new(ObsConfig::default());
        let args = backend.build_launch_args();

        assert_eq!(
            args,
            vec![
                "--minimize-to-tray",
                "--startreplaybuffer",
                "--disable-updater",
                "--disable-missing-files-check",
                "--profile",
                "FlareCapture",
                "--collection",
                "FlareCapture",
            ]
        );
    }
}
