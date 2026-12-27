use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use obws::Client;
use obws::events::Event;
use obws::requests::sources::{SaveScreenshot, SourceId};
use tokio::process::{Child, Command};
use tokio::sync::{RwLock, broadcast};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::backend::native_still::display::query_primary_display_summary;
use crate::backend::obs_setup::{
    is_obs_running, locate_obs_executable, sync_flare_profile_color_mode,
};
use crate::backend::{BackendError, BackendEvent, BackendStatus, CaptureBackend};
use crate::config::ObsConfig;

/// OBS Studio backend controlled strictly through `obs-websocket` v5 (`obws`).
/// All OBS-specific flags, profile/collection isolation, and WebSocket types stay in this file.
pub struct ObsBackend {
    config: ObsConfig,
    client: Option<Arc<Client>>,
    obs_child: Option<Child>,
    event_task: Option<JoinHandle<()>>,
    events_tx: broadcast::Sender<BackendEvent>,
    status: Arc<RwLock<BackendStatus>>,
    intentional_stop: Arc<AtomicBool>,
    launched_with_hdr: Option<bool>,
}

impl ObsBackend {
    pub fn new(config: ObsConfig) -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            config,
            client: None,
            obs_child: None,
            event_task: None,
            events_tx,
            status: Arc::new(RwLock::new(BackendStatus::Disconnected)),
            intentional_stop: Arc::new(AtomicBool::new(false)),
            launched_with_hdr: None,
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

    async fn set_status(&self, new_status: BackendStatus) {
        *self.status.write().await = new_status.clone();
        let _ = self.events_tx.send(BackendEvent::StatusChanged(new_status));
    }

    async fn connect_ws(&self) -> Result<Client, obws::error::Error> {
        Client::connect(
            &self.config.ws_host,
            self.config.ws_port,
            self.config.ws_password.as_deref(),
        )
        .await
    }

    fn spawn_obs_process(&mut self) -> Result<(), BackendError> {
        let exe = locate_obs_executable(&self.config.executable_path);
        if !exe.exists() {
            return Err(BackendError::ExecutableNotFound(exe));
        }

        let work_dir = exe
            .parent()
            .ok_or_else(|| BackendError::LaunchFailed("invalid OBS executable path".to_string()))?;

        if self.config.auto_match_display_hdr {
            let display = query_primary_display_summary();
            match sync_flare_profile_color_mode(&self.config.profile, display.hdr_enabled) {
                Ok(_) => {
                    self.launched_with_hdr = Some(display.hdr_enabled);
                }
                Err(err) => {
                    warn!(error = %err, "Failed to sync FlareCapture HDR/SDR profile before launch");
                }
            }
        }

        let args = self.build_launch_args();

        info!(exe = %exe.display(), args = ?args, "Launching headless OBS Studio");

        let child = Command::new(&exe)
            .args(&args)
            .current_dir(work_dir)
            .spawn()
            .map_err(|e| BackendError::LaunchFailed(e.to_string()))?;

        self.obs_child = Some(child);
        Ok(())
    }

    fn require_client(&self) -> Result<&Arc<Client>, BackendError> {
        self.client.as_ref().ok_or(BackendError::NotConnected)
    }

    fn spawn_event_listener(&mut self, client: Arc<Client>) {
        if let Some(handle) = self.event_task.take() {
            handle.abort();
        }

        let events_tx = self.events_tx.clone();
        let status_lock = self.status.clone();
        let intentional_stop = self.intentional_stop.clone();

        let handle = tokio::spawn(async move {
            let events = match client.events() {
                Ok(stream) => stream,
                Err(err) => {
                    warn!(error = %err, "Failed to subscribe to OBS WebSocket events");
                    let _ = events_tx.send(BackendEvent::Error(format!(
                        "OBS event stream error: {err}"
                    )));
                    return;
                }
            };

            futures_util::pin_mut!(events);
            while let Some(event) = events.next().await {
                match event {
                    Event::ReplayBufferSaved { path } => {
                        info!(path = %path.display(), "OBS saved replay buffer clip");
                        let _ = events_tx.send(BackendEvent::ReplaySaved { path });
                    }
                    Event::ReplayBufferStateChanged { active, .. } => {
                        let mut guard = status_lock.write().await;
                        let recording_active = match *guard {
                            BackendStatus::Ready {
                                recording_active, ..
                            } => recording_active,
                            _ => false,
                        };
                        let next = BackendStatus::Ready {
                            replay_active: active,
                            recording_active,
                        };
                        *guard = next.clone();
                        drop(guard);
                        let _ = events_tx.send(BackendEvent::StatusChanged(next));
                    }
                    Event::RecordStateChanged { active, path, .. } => {
                        let mut guard = status_lock.write().await;
                        let replay_active = match *guard {
                            BackendStatus::Ready { replay_active, .. } => replay_active,
                            _ => false,
                        };
                        let next = BackendStatus::Ready {
                            replay_active,
                            recording_active: active,
                        };
                        *guard = next.clone();
                        drop(guard);
                        let _ = events_tx.send(BackendEvent::StatusChanged(next));

                        if !active
                            && let Some(saved_path) = path
                            && !saved_path.is_empty()
                        {
                            let p = PathBuf::from(saved_path);
                            info!(path = %p.display(), "OBS recording stopped");
                            let _ = events_tx.send(BackendEvent::RecordingStopped { path: p });
                        }
                    }
                    Event::ExitStarted => {
                        info!("OBS Studio exit started");
                        *status_lock.write().await = BackendStatus::Disconnected;
                        let _ = events_tx
                            .send(BackendEvent::StatusChanged(BackendStatus::Disconnected));
                        if !intentional_stop.load(Ordering::SeqCst) {
                            let _ = events_tx.send(BackendEvent::ConnectionLost);
                        }
                        break;
                    }
                    other => {
                        debug!(event = ?other, "Ignored OBS event");
                    }
                }
            }

            // Stream ended (OBS disconnected)
            let mut guard = status_lock.write().await;
            if *guard != BackendStatus::Disconnected {
                *guard = BackendStatus::Disconnected;
                drop(guard);
                let _ = events_tx.send(BackendEvent::StatusChanged(BackendStatus::Disconnected));
                if !intentional_stop.load(Ordering::SeqCst) {
                    let _ = events_tx.send(BackendEvent::ConnectionLost);
                }
            }
        });

        self.event_task = Some(handle);
    }
}

#[async_trait]
impl CaptureBackend for ObsBackend {
    async fn start(&mut self) -> Result<(), BackendError> {
        self.intentional_stop.store(false, Ordering::SeqCst);
        self.set_status(BackendStatus::Connecting).await;

        // 1. Try attaching to an already-running OBS instance first
        let client = match self.connect_ws().await {
            Ok(c) => {
                info!("Attached to running OBS Studio via obs-websocket v5");
                c
            }
            Err(first_err) => {
                if !self.config.auto_launch {
                    self.set_status(BackendStatus::Disconnected).await;
                    return Err(BackendError::Communication(format!(
                        "could not connect to OBS WebSocket ({first_err}) and auto_launch is disabled"
                    )));
                }

                if !is_obs_running() {
                    if let Err(err) = self.spawn_obs_process() {
                        self.set_status(BackendStatus::Disconnected).await;
                        return Err(err);
                    }
                } else {
                    info!("OBS Studio process is already running; waiting for WebSocket server");
                }

                // Startup retry window only (zero polling once connected)
                let mut connected = None;
                let mut last_err = first_err.to_string();
                for attempt in 1..=30 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    match self.connect_ws().await {
                        Ok(c) => {
                            info!(attempts = attempt, "Connected to OBS WebSocket v5");
                            connected = Some(c);
                            break;
                        }
                        Err(err) => {
                            last_err = err.to_string();
                        }
                    }
                }

                match connected {
                    Some(c) => c,
                    None => {
                        self.set_status(BackendStatus::Disconnected).await;
                        return Err(BackendError::Communication(format!(
                            "timed out connecting to OBS WebSocket at {}:{}: {last_err}",
                            self.config.ws_host, self.config.ws_port
                        )));
                    }
                }
            }
        };

        let client = Arc::new(client);

        // Query initial replay buffer & recording states
        let replay_active = client.replay_buffer().status().await.unwrap_or(false);
        let recording_active = client
            .recording()
            .status()
            .await
            .map(|s| s.active)
            .unwrap_or(false);

        // Ensure replay buffer starts if configured
        let replay_active = if self.config.auto_start_replay_buffer && !replay_active {
            match client.replay_buffer().start().await {
                Ok(()) => true,
                Err(err) => {
                    warn!(error = %err, "Could not auto-start OBS replay buffer");
                    false
                }
            }
        } else {
            replay_active
        };

        self.spawn_event_listener(client.clone());
        self.client = Some(client);
        self.set_status(BackendStatus::Ready {
            replay_active,
            recording_active,
        })
        .await;

        Ok(())
    }

    async fn stop(&mut self) -> Result<(), BackendError> {
        self.intentional_stop.store(true, Ordering::SeqCst);
        self.launched_with_hdr = None;
        if let Some(client) = self.client.take() {
            if let Ok(rec) = client.recording().status().await
                && rec.active
            {
                let _ = client.recording().stop().await;
            }
            if let Ok(true) = client.replay_buffer().status().await {
                let _ = client.replay_buffer().stop().await;
            }
        }

        if let Some(handle) = self.event_task.take() {
            handle.abort();
        }

        if self.config.stop_obs_on_exit
            && let Some(mut child) = self.obs_child.take()
        {
            info!("Shutting down OBS Studio instance launched by Flare");
            // Give OBS a short window to flush fragmented MP4 trailer cleanly before terminating
            tokio::time::sleep(Duration::from_millis(400)).await;
            let _ = child.start_kill();
            let _ = child.wait().await;
        }

        self.set_status(BackendStatus::Disconnected).await;
        Ok(())
    }

    async fn status(&self) -> BackendStatus {
        self.status.read().await.clone()
    }

    async fn set_replay_buffer(&mut self, enabled: bool) -> Result<(), BackendError> {
        let client = self.require_client()?;
        if enabled {
            client
                .replay_buffer()
                .start()
                .await
                .map_err(|e| BackendError::Communication(e.to_string()))?;
        } else {
            client
                .replay_buffer()
                .stop()
                .await
                .map_err(|e| BackendError::Communication(e.to_string()))?;
        }
        Ok(())
    }

    async fn save_replay(&mut self) -> Result<(), BackendError> {
        let client = self.require_client()?;
        client
            .replay_buffer()
            .save()
            .await
            .map_err(|e| BackendError::Communication(e.to_string()))?;
        Ok(())
    }

    async fn start_recording(&mut self) -> Result<(), BackendError> {
        let client = self.require_client()?;
        client
            .recording()
            .start()
            .await
            .map_err(|e| BackendError::Communication(e.to_string()))?;
        Ok(())
    }

    async fn stop_recording(&mut self) -> Result<(), BackendError> {
        let client = self.require_client()?;
        client
            .recording()
            .stop()
            .await
            .map_err(|e| BackendError::Communication(e.to_string()))?;
        Ok(())
    }

    async fn take_screenshot(&mut self, target_path: &Path) -> Result<PathBuf, BackendError> {
        let client = self.require_client()?;
        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| BackendError::Communication(e.to_string()))?;
        }

        let scene = client
            .scenes()
            .current_program_scene()
            .await
            .map_err(|e| BackendError::Communication(e.to_string()))?;

        client
            .sources()
            .save_screenshot(SaveScreenshot {
                source: SourceId::Name(&scene.id.name),
                width: None,
                height: None,
                compression_quality: None,
                format: "png",
                file_path: target_path,
            })
            .await
            .map_err(|e| BackendError::Communication(e.to_string()))?;

        Ok(target_path.to_path_buf())
    }

    fn display_color_mismatch_hint(&self, display_hdr: bool) -> Option<String> {
        if !self.config.auto_match_display_hdr {
            return None;
        }
        let obs_hdr = self.launched_with_hdr?;
        if obs_hdr == display_hdr {
            return None;
        }
        if display_hdr {
            Some(
                "Windows HDR turned ON while OBS is running in SDR (Rec. 709). \
                 Restart Flare or cycle Standby to switch OBS to 10-bit Rec. 2100 PQ."
                    .to_string(),
            )
        } else {
            Some(
                "Windows HDR turned OFF while OBS is running in HDR (Rec. 2100 PQ). \
                 Restart Flare or cycle Standby to switch OBS to SDR (Rec. 709)."
                    .to_string(),
            )
        }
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
