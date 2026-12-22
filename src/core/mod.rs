pub mod active_game;
pub mod hotkeys;
pub mod organizer;

use std::collections::VecDeque;
use std::path::Path;

use chrono::{DateTime, Local};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::backend::{BackendEvent, BackendStatus, CaptureBackend};
use crate::config::{Config, HotkeyConfig};
use crate::core::active_game::detect_active_game;
use crate::core::organizer::{build_capture_path, organize_capture_async};
use crate::ui::notify::{self, CueKind};

/// Semantic actions triggered by global hotkeys or tray menu items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlareAction {
    SaveReplay,
    ToggleRecording,
    TakeScreenshot,
    ToggleReplayBuffer,
    OpenCapturesFolder,
    OpenConfigFile,
    ReloadConfig,
    RunBackendSetup,
    Quit,
}

/// Commands pushed from the async controller to the native Win32 UI thread.
#[derive(Debug, Clone)]
pub enum UiCommand {
    UpdateStatus(BackendStatus),
    UpdateHotkeys(HotkeyConfig),
    RunBackendSetupPrompt,
    Quit,
}

/// Pure event-driven controller coordinating actions, backend events, organization, and UI feedback.
/// Strictly speaks only through `CaptureBackend`—never imports OBS internals.
pub struct CoreController {
    config: Config,
    backend: Box<dyn CaptureBackend>,
    ui_tx: Box<dyn Fn(UiCommand) + Send + Sync>,
    pending_replays: VecDeque<(String, DateTime<Local>)>,
    active_recording: Option<(String, DateTime<Local>)>,
}

impl CoreController {
    pub fn new(
        config: Config,
        backend: Box<dyn CaptureBackend>,
        ui_tx: Box<dyn Fn(UiCommand) + Send + Sync>,
    ) -> Self {
        Self {
            config,
            backend,
            ui_tx,
            pending_replays: VecDeque::new(),
            active_recording: None,
        }
    }

    /// Runs the controller event loop until `FlareAction::Quit` is received.
    pub async fn run(mut self, mut action_rx: mpsc::UnboundedReceiver<FlareAction>) {
        let mut backend_events = self.backend.subscribe_events();

        if let Err(err) = self.backend.start().await {
            warn!(error = %err, "Initial capture backend startup failed");
            notify::notify_message(
                &self.config.notifications,
                "Flare — Capture Engine Offline",
                &format!(
                    "{err}. Right-click the Flare tray icon and select 'Setup / Reset OBS Profile...'."
                ),
                CueKind::Error,
            );
        }

        loop {
            tokio::select! {
                Some(action) = action_rx.recv() => {
                    if !self.handle_action(action).await {
                        break;
                    }
                }
                event = backend_events.recv() => {
                    match event {
                        Ok(ev) => self.handle_backend_event(ev).await,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!(skipped = n, "Backend event stream lagged");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            warn!("Backend event channel closed");
                            break;
                        }
                    }
                }
            }
        }

        if let Err(err) = self.backend.stop().await {
            warn!(error = %err, "Error stopping capture backend cleanly");
        }
        (self.ui_tx)(UiCommand::Quit);
    }

    async fn handle_action(&mut self, action: FlareAction) -> bool {
        match action {
            FlareAction::SaveReplay => {
                let game = detect_active_game();
                let ts = Local::now();
                info!(game = %game, "Saving replay buffer clip");
                self.pending_replays.push_back((game, ts));
                if let Err(err) = self.backend.save_replay().await {
                    self.pending_replays.pop_back();
                    error!(error = %err, "Failed to save replay clip");
                    notify::notify_message(
                        &self.config.notifications,
                        "Flare — Replay Failed",
                        &err.to_string(),
                        CueKind::Error,
                    );
                }
            }
            FlareAction::ToggleRecording => match self.backend.status().await {
                BackendStatus::Ready {
                    recording_active: true,
                    ..
                } => {
                    info!("Stopping active recording");
                    if let Err(err) = self.backend.stop_recording().await {
                        error!(error = %err, "Failed to stop recording");
                        notify::notify_message(
                            &self.config.notifications,
                            "Flare — Recording Error",
                            &err.to_string(),
                            CueKind::Error,
                        );
                    }
                }
                BackendStatus::Ready {
                    recording_active: false,
                    ..
                } => {
                    let game = detect_active_game();
                    let ts = Local::now();
                    info!(game = %game, "Starting video recording");
                    self.active_recording = Some((game.clone(), ts));
                    match self.backend.start_recording().await {
                        Ok(()) => {
                            notify::notify_message(
                                &self.config.notifications,
                                "Flare — Recording Started",
                                &format!("Capturing {game}"),
                                CueKind::Capture,
                            );
                        }
                        Err(err) => {
                            self.active_recording = None;
                            error!(error = %err, "Failed to start recording");
                            notify::notify_message(
                                &self.config.notifications,
                                "Flare — Recording Error",
                                &err.to_string(),
                                CueKind::Error,
                            );
                        }
                    }
                }
                _ => {
                    notify::notify_message(
                        &self.config.notifications,
                        "Flare — Engine Disconnected",
                        "Capture backend is not connected yet.",
                        CueKind::Error,
                    );
                }
            },
            FlareAction::TakeScreenshot => {
                let game = detect_active_game();
                let ts = Local::now();
                let dest = build_capture_path(&self.config.output_dir, &game, ts, "png");
                info!(game = %game, path = %dest.display(), "Taking screenshot");
                match self.backend.take_screenshot(&dest).await {
                    Ok(saved) => {
                        let name = saved
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("screenshot.png");
                        notify::notify_message(
                            &self.config.notifications,
                            "Flare — Screenshot Saved",
                            &format!("{game}/{name}"),
                            CueKind::Capture,
                        );
                    }
                    Err(err) => {
                        error!(error = %err, "Failed to take screenshot");
                        notify::notify_message(
                            &self.config.notifications,
                            "Flare — Screenshot Failed",
                            &err.to_string(),
                            CueKind::Error,
                        );
                    }
                }
            }
            FlareAction::ToggleReplayBuffer => match self.backend.status().await {
                BackendStatus::Ready { replay_active, .. } => {
                    let target = !replay_active;
                    if let Err(err) = self.backend.set_replay_buffer(target).await {
                        error!(error = %err, "Failed to toggle replay buffer");
                        notify::notify_message(
                            &self.config.notifications,
                            "Flare — Replay Buffer Error",
                            &err.to_string(),
                            CueKind::Error,
                        );
                    }
                }
                _ => {
                    if let Err(err) = self.backend.start().await {
                        notify::notify_message(
                            &self.config.notifications,
                            "Flare — Reconnect Failed",
                            &err.to_string(),
                            CueKind::Error,
                        );
                    }
                }
            },
            FlareAction::OpenCapturesFolder => {
                let _ = std::fs::create_dir_all(&self.config.output_dir);
                open_in_shell(&self.config.output_dir);
            }
            FlareAction::OpenConfigFile => {
                if let Ok(path) = Config::config_path() {
                    open_in_shell(&path);
                }
            }
            FlareAction::ReloadConfig => match Config::load_or_create() {
                Ok(new_cfg) => {
                    info!(output_dir = %new_cfg.output_dir.display(), "Reloaded config.toml");
                    (self.ui_tx)(UiCommand::UpdateHotkeys(new_cfg.hotkeys.clone()));
                    self.config = new_cfg;
                    notify::notify_message(
                        &self.config.notifications,
                        "Flare — Config Reloaded",
                        "Updated hotkeys and output settings.",
                        CueKind::Capture,
                    );
                }
                Err(err) => {
                    error!(error = %err, "Failed to reload config.toml");
                    notify::notify_message(
                        &self.config.notifications,
                        "Flare — Config Error",
                        &err.to_string(),
                        CueKind::Error,
                    );
                }
            },
            FlareAction::RunBackendSetup => {
                (self.ui_tx)(UiCommand::RunBackendSetupPrompt);
            }
            FlareAction::Quit => {
                info!("Quit requested");
                return false;
            }
        }
        true
    }

    async fn handle_backend_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::StatusChanged(status) => {
                info!(status = ?status, "Capture backend status changed");
                (self.ui_tx)(UiCommand::UpdateStatus(status));
            }
            BackendEvent::ReplaySaved { path } => {
                let (game, ts) = self
                    .pending_replays
                    .pop_front()
                    .unwrap_or_else(|| (detect_active_game(), Local::now()));
                let out_dir = self.config.output_dir.clone();
                let notif_cfg = self.config.notifications.clone();

                tokio::spawn(async move {
                    match organize_capture_async(path, out_dir, game.clone(), ts).await {
                        Ok(dest) => {
                            let file = dest
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("replay.mp4");
                            info!(path = %dest.display(), "Organized replay clip");
                            notify::notify_message(
                                &notif_cfg,
                                "Flare — Replay Saved",
                                &format!("{game}/{file}"),
                                CueKind::Capture,
                            );
                        }
                        Err(err) => {
                            error!(error = %err, "Failed to organize replay clip");
                            notify::notify_message(
                                &notif_cfg,
                                "Flare — Clip Move Error",
                                &err.to_string(),
                                CueKind::Error,
                            );
                        }
                    }
                });
            }
            BackendEvent::RecordingStopped { path } => {
                let (game, ts) = self
                    .active_recording
                    .take()
                    .unwrap_or_else(|| (detect_active_game(), Local::now()));
                let out_dir = self.config.output_dir.clone();
                let notif_cfg = self.config.notifications.clone();

                tokio::spawn(async move {
                    match organize_capture_async(path, out_dir, game.clone(), ts).await {
                        Ok(dest) => {
                            let file = dest
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("recording.mp4");
                            info!(path = %dest.display(), "Organized recording");
                            notify::notify_message(
                                &notif_cfg,
                                "Flare — Recording Saved",
                                &format!("{game}/{file}"),
                                CueKind::Capture,
                            );
                        }
                        Err(err) => {
                            error!(error = %err, "Failed to organize recording");
                            notify::notify_message(
                                &notif_cfg,
                                "Flare — Recording Move Error",
                                &err.to_string(),
                                CueKind::Error,
                            );
                        }
                    }
                });
            }
            BackendEvent::Error(msg) => {
                warn!(message = %msg, "Capture backend error");
                notify::notify_message(
                    &self.config.notifications,
                    "Flare — Backend Error",
                    &msg,
                    CueKind::Error,
                );
            }
        }
    }
}

fn open_in_shell(path: &Path) {
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}
