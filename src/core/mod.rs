pub mod active_game;
pub mod autostart;
pub mod gamebar;
pub mod hotkeys;
pub mod organizer;
pub mod xbox_share;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::Instant;
use tracing::{error, info, warn};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::backend::native_still::display::{DisplayColorSummary, query_primary_display_summary};
use crate::backend::native_still::{
    NativeStillResult, capture_native_frame, current_foreground_hwnd, encode_and_save_avif,
    finalize_backend_png,
};
use crate::backend::obs_setup::{SetupStatus, check_setup_status};
use crate::backend::{BackendEvent, BackendStatus, CaptureBackend, VideoUpdate};
use crate::config::{Config, HotkeyConfig, IdleMode, ScreenshotConfig, format_replay_duration};
use crate::core::active_game::{detect_active_game, detect_fullscreen_game_for_hwnd};
use crate::core::organizer::{capture_directory, organize_capture_async, reserve_capture_path};
use crate::core::xbox_share::XboxShareRuntimeStatus;
use crate::ui::ipc::{
    DashboardProcessHandle, DashboardSnapshot, HostToUiMessage, SimpleDashboardAction,
    UiToHostMessage,
};
use crate::ui::notify::{self, CueKind};
use crate::ui::preview::{CaptureKind, Preview, Thumbnail};

pub const MAX_RECONNECT_ATTEMPTS: u32 = 6;

/// Exponential backoff delay for WebSocket reconnect attempts (`1s, 2s, 4s, 8s, 15s, 15s`).
pub fn reconnect_backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(4);
    let secs = (1u64 << shift).min(15);
    Duration::from_secs(secs)
}

/// Semantic actions triggered by global hotkeys, tray menu items, dashboard UI, or Win32 events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlareAction {
    OpenDashboard,
    ApplyConfig(Box<Config>),
    SaveReplay,
    ToggleRecording,
    TakeScreenshot,
    ToggleReplayBuffer,
    ToggleEngineStandby,
    ToggleIdleMode,
    ToggleAutoStart,
    ToggleGameBarOverride,
    XboxSharePressed,
    XboxShareReleased,
    ForegroundWindowChanged(isize),
    DisplayConfigChanged,
    OpenCapturesFolder,
    OpenConfigFile,
    ReloadConfig,
    RunBackendSetup,
    Quit,
}

/// Commands pushed from the async controller to the native Win32 UI thread.
#[derive(Debug, Clone)]
pub enum UiCommand {
    ShowCapture(Preview),
    UpdateStatus(BackendStatus),
    UpdateReplayDuration(u32),
    UpdateHotkeys(HotkeyConfig),
    RunBackendSetupPrompt,
    Quit { after_preview: bool },
}

/// Pure event-driven controller coordinating actions, backend events, organization, and UI feedback.
/// Strictly speaks only through `CaptureBackend`—never imports OBS internals.
pub struct CoreController {
    config: Config,
    backend: Box<dyn CaptureBackend>,
    ui_tx: Arc<dyn Fn(UiCommand) + Send + Sync>,
    action_tx: mpsc::UnboundedSender<FlareAction>,
    dashboard: Option<DashboardProcessHandle>,
    pending_replays: VecDeque<(String, DateTime<Local>)>,
    active_recording: Option<(String, DateTime<Local>)>,
    in_standby: bool,
    last_status: BackendStatus,
    video_update: VideoUpdate,
    reconnect_deadline: Option<(Instant, u32)>,
    standby_deadline: Option<Instant>,
    share_hold_deadline: Option<Instant>,
    share_pressed: bool,
    share_long_press_fired: bool,
    xbox_share_status: XboxShareRuntimeStatus,
    last_display: DisplayColorSummary,
    color_deadline: Option<Instant>,
    screenshot_slots: Arc<Semaphore>,
    screenshot_encode_sem: Arc<Semaphore>,
}

impl CoreController {
    pub fn new(
        config: Config,
        backend: Box<dyn CaptureBackend>,
        ui_tx: Box<dyn Fn(UiCommand) + Send + Sync>,
        action_tx: mpsc::UnboundedSender<FlareAction>,
        xbox_share_status: XboxShareRuntimeStatus,
    ) -> Self {
        let in_standby = config.idle_mode == IdleMode::OnDemand;
        let last_status = if in_standby {
            BackendStatus::Standby
        } else {
            BackendStatus::Connecting
        };
        let last_display = query_primary_display_summary();
        Self {
            config,
            backend,
            ui_tx: ui_tx.into(),
            action_tx,
            dashboard: None,
            pending_replays: VecDeque::new(),
            active_recording: None,
            in_standby,
            last_status,
            video_update: VideoUpdate::Current,
            reconnect_deadline: None,
            standby_deadline: None,
            share_hold_deadline: None,
            share_pressed: false,
            share_long_press_fired: false,
            xbox_share_status,
            last_display,
            color_deadline: None,
            screenshot_slots: Arc::new(Semaphore::new(2)),
            screenshot_encode_sem: Arc::new(Semaphore::new(1)),
        }
    }

    fn notify(&self, title: &str, body: &str, cue: CueKind) {
        notify::notify_message(&self.config.notifications, &*self.ui_tx, title, body, cue);
    }

    fn build_dashboard_snapshot(&self) -> DashboardSnapshot {
        let (obs_setup_ready, obs_missing_items) =
            match check_setup_status(&self.config.backend.obs) {
                Ok(SetupStatus::Ready) => (true, Vec::new()),
                Ok(SetupStatus::NeedsSetup { missing }) => (false, missing),
                Err(_) => (false, vec!["Unable to read OBS config".to_string()]),
            };

        DashboardSnapshot {
            sound_available: crate::ui::sound::available(),
            status: self.last_status.clone(),
            recording_started: self
                .active_recording
                .as_ref()
                .map(|(_, time)| time.timestamp()),
            video_update: self.video_update.clone(),
            video_hdr: self.backend.video_hdr(),
            display: self.last_display.clone(),
            config: self.config.clone(),
            autostart_enabled: autostart::is_enabled(),
            gamebar_overridden: gamebar::is_overridden(),
            xbox_share_status: self.xbox_share_status.clone(),
            obs_setup_ready,
            obs_missing_items,
        }
    }

    fn push_dashboard_snapshot(&mut self) {
        if let Some(ref handle) = self.dashboard {
            if handle.is_alive() {
                let snap = self.build_dashboard_snapshot();
                if !handle.send(HostToUiMessage::Snapshot(Box::new(snap))) {
                    self.dashboard = None;
                }
            } else {
                self.dashboard = None;
            }
        }
    }

    fn set_ui_status(&mut self, status: BackendStatus) {
        self.last_status = status.clone();
        (self.ui_tx)(UiCommand::UpdateStatus(status));
        self.push_dashboard_snapshot();
    }

    fn open_or_focus_dashboard(&mut self) {
        if let Some(ref handle) = self.dashboard {
            if handle.is_alive() && handle.send(HostToUiMessage::Focus) {
                self.push_dashboard_snapshot();
                return;
            }
            self.dashboard = None;
        }

        let snap = self.build_dashboard_snapshot();
        let tx = self.action_tx.clone();
        match DashboardProcessHandle::spawn(snap, move |msg| {
            let action = match msg {
                UiToHostMessage::PreviewSound { pack, cue, volume } => {
                    crate::ui::sound::preview(pack, cue, volume);
                    return;
                }
                UiToHostMessage::TriggerAction(simple) => match simple {
                    SimpleDashboardAction::SaveReplay => FlareAction::SaveReplay,
                    SimpleDashboardAction::ToggleRecording => FlareAction::ToggleRecording,
                    SimpleDashboardAction::TakeScreenshot => FlareAction::TakeScreenshot,
                    SimpleDashboardAction::ToggleReplayBuffer => FlareAction::ToggleReplayBuffer,
                    SimpleDashboardAction::ToggleEngineStandby => FlareAction::ToggleEngineStandby,
                    SimpleDashboardAction::ToggleIdleMode => FlareAction::ToggleIdleMode,
                    SimpleDashboardAction::ToggleAutoStart => FlareAction::ToggleAutoStart,
                    SimpleDashboardAction::ToggleGameBarOverride => {
                        FlareAction::ToggleGameBarOverride
                    }
                    SimpleDashboardAction::RunBackendSetup => FlareAction::RunBackendSetup,
                    SimpleDashboardAction::OpenCapturesFolder => FlareAction::OpenCapturesFolder,
                    SimpleDashboardAction::OpenConfigFile => FlareAction::OpenConfigFile,
                },
                UiToHostMessage::ApplyConfig(cfg) => FlareAction::ApplyConfig(cfg),
            };
            let _ = tx.send(action);
        }) {
            Ok(handle) => {
                info!("Opened Flare Dashboard window");
                self.dashboard = Some(handle);
            }
            Err(err) => {
                error!(error = %err, "Failed to open Flare Dashboard window");
                self.notify("Flare — Dashboard Error", &err.to_string(), CueKind::Error);
            }
        }
    }

    /// Runs the controller event loop until `FlareAction::Quit` is received.
    /// Uses zero background polling: sleeps silently in kernel/Tokio until an event or armed deadline fires.
    pub async fn run(
        mut self,
        mut action_rx: mpsc::UnboundedReceiver<FlareAction>,
        setup_ready: bool,
    ) {
        let mut backend_events = self.backend.subscribe_events();

        (self.ui_tx)(UiCommand::UpdateReplayDuration(
            self.config.backend.obs.replay_buffer_seconds,
        ));

        if self.in_standby {
            info!("Starting Flare in On-Demand standby mode (0% capture engine overhead)");
            self.set_ui_status(BackendStatus::Standby);
        } else if !setup_ready {
            self.set_ui_status(BackendStatus::Disconnected);
        } else if let Err(err) = self.backend.start().await {
            warn!(error = %err, "Initial capture backend startup failed");
            self.notify(
                "Flare — Capture Engine Offline",
                &format!("{err}. Open Settings → Video & replay to review OBS setup."),
                CueKind::Error,
            );
        }

        loop {
            let reconnect_sleep = async {
                match self.reconnect_deadline {
                    Some((deadline, _)) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            let standby_sleep = async {
                match self.standby_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            let color_sleep = async {
                match self.color_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            let share_hold_sleep = async {
                match self.share_hold_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };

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
                _ = reconnect_sleep => {
                    self.run_reconnect_attempt().await;
                }
                _ = standby_sleep => {
                    self.enter_standby_if_idle().await;
                }
                _ = color_sleep => {
                    self.color_deadline = None;
                    self.sync_display_color().await;
                }
                _ = share_hold_sleep => {
                    self.handle_xbox_share_long_press().await;
                }
            }
        }

        if let Some(handle) = self.dashboard.take() {
            let _ = handle.send(HostToUiMessage::Shutdown);
        }
        let after_preview = self.stop_backend().await && self.config.notifications.toast;
        (self.ui_tx)(UiCommand::Quit { after_preview });
    }

    // During teardown the backend returns the final recording directly.
    async fn stop_backend(&mut self) -> bool {
        match self.backend.stop().await {
            Ok(Some(path)) => {
                self.finish_recording(path).await;
                true
            }
            Ok(None) => false,
            Err(err) => {
                warn!(error = %err, "Error stopping capture backend cleanly");
                false
            }
        }
    }

    fn finish_recording(&mut self, path: PathBuf) -> impl Future<Output = ()> + Send + 'static {
        let ui = self.ui_tx.clone();
        let (game, ts) = self
            .active_recording
            .take()
            .unwrap_or_else(|| (detect_active_game(), Local::now()));
        let out_dir = capture_directory(&self.config, &game);
        let notifications = self.config.notifications.clone();
        async move {
            match organize_capture_async(path, out_dir, ts).await {
                Ok(dest) => {
                    info!(path = %dest.display(), "Organized recording");
                    notify::capture_saved(
                        &notifications,
                        &*ui,
                        CaptureKind::Recording,
                        &game,
                        &dest,
                    )
                    .await;
                }
                Err(err) => {
                    error!(error = %err, "Failed to organize recording");
                    notify::notify_message(
                        &notifications,
                        &*ui,
                        "Flare — Recording Move Error",
                        &err.to_string(),
                        CueKind::Error,
                    );
                }
            }
        }
    }

    async fn wake_engine(&mut self, reason_game: Option<&str>) -> bool {
        self.in_standby = false;
        self.standby_deadline = None;
        self.reconnect_deadline = None;

        match self.backend.start().await {
            Ok(()) => {
                if let Some(game) = reason_game {
                    let dur = format_replay_duration(self.config.backend.obs.replay_buffer_seconds);
                    self.notify(
                        "Flare — Engine Awake",
                        &format!("Detected {game} — {dur} replay buffer active."),
                        CueKind::Status,
                    );
                }
                true
            }
            Err(err) => {
                warn!(error = %err, "Failed to wake capture engine");
                self.notify("Flare — Wake Failed", &err.to_string(), CueKind::Error);
                if self.config.idle_mode == IdleMode::OnDemand {
                    self.in_standby = true;
                    self.set_ui_status(BackendStatus::Standby);
                }
                false
            }
        }
    }

    async fn enter_standby(&mut self, notify_user: bool) {
        self.reconnect_deadline = None;
        self.standby_deadline = None;
        self.in_standby = true;

        let finished_recording = self.stop_backend().await;
        self.set_ui_status(BackendStatus::Standby);
        info!("Capture engine entered Standby mode");

        if notify_user && !finished_recording {
            self.notify(
                "Flare — Standby Mode",
                "Capture engine paused to save power. HDR/SDR screenshots stay active.",
                CueKind::Status,
            );
        }
    }

    async fn enter_standby_if_idle(&mut self) {
        self.standby_deadline = None;
        if self.config.idle_mode != IdleMode::OnDemand || self.in_standby {
            return;
        }
        if matches!(
            self.backend.status().await,
            BackendStatus::Ready {
                recording_active: true,
                ..
            }
        ) {
            return;
        }
        info!("On-Demand idle timeout reached; putting capture engine to standby");
        self.enter_standby(false).await;
    }

    async fn run_reconnect_attempt(&mut self) {
        let Some((_, attempt)) = self.reconnect_deadline.take() else {
            return;
        };
        if self.in_standby {
            return;
        }

        info!(
            attempt,
            max = MAX_RECONNECT_ATTEMPTS,
            "Attempting automatic capture backend reconnect"
        );
        self.set_ui_status(BackendStatus::Reconnecting {
            attempt,
            max_attempts: MAX_RECONNECT_ATTEMPTS,
        });

        match self.backend.start().await {
            Ok(()) => {
                info!(attempt, "Reconnected to capture backend");
                self.notify(
                    "Flare — Reconnected",
                    "Capture engine connection restored.",
                    CueKind::Status,
                );
            }
            Err(err) => {
                warn!(attempt, error = %err, "Reconnect attempt failed");
                if attempt < MAX_RECONNECT_ATTEMPTS {
                    let next = attempt + 1;
                    let delay = reconnect_backoff_delay(next);
                    self.reconnect_deadline = Some((Instant::now() + delay, next));
                    self.set_ui_status(BackendStatus::Reconnecting {
                        attempt: next,
                        max_attempts: MAX_RECONNECT_ATTEMPTS,
                    });
                } else {
                    self.set_ui_status(BackendStatus::Disconnected);
                    self.notify(
                        "Flare — Capture Engine Offline",
                        "Automatic reconnect stopped after 6 attempts. Left-click the tray icon and choose Wake Capture Engine.",
                        CueKind::Error,
                    );
                }
            }
        }
    }

    async fn sync_display_color(&mut self) {
        let summary = query_primary_display_summary();
        let hdr = summary.hdr_enabled;
        if summary != self.last_display {
            info!(
                width = summary.width,
                height = summary.height,
                hdr,
                "Display configuration changed"
            );
            self.last_display = summary;
            self.push_dashboard_snapshot();
        }
        if self.in_standby
            || !self.config.backend.obs.auto_match_display_hdr
            || self.backend.video_hdr() != Some(!hdr)
        {
            return;
        }
        if !can_switch_color(
            &self.last_status,
            self.active_recording.is_some(),
            self.pending_replays.len(),
        ) {
            info!("Deferring OBS color switch until capture finishes");
            return;
        }
        let mode = if hdr { "10-bit HDR" } else { "8-bit SDR" };
        info!(mode, "Matching OBS video to display");
        match self.backend.match_display_color(hdr).await {
            Ok(()) => self.notify(
                "Flare — Video color updated",
                &format!("Switched to {mode}. Replay history reset."),
                CueKind::Status,
            ),
            Err(err) => {
                warn!(error = %err, "Could not match OBS color mode");
                self.notify("Flare — Video color", &err.to_string(), CueKind::Error);
            }
        }
        self.push_dashboard_snapshot();
    }

    async fn apply_video_settings(&mut self) {
        self.video_update = match self.backend.apply_video_settings().await {
            Ok(state) => state,
            Err(err) => {
                warn!(error = %err, "Unable to apply video settings");
                self.notify(
                    "Flare — Video settings not applied",
                    &err.to_string(),
                    CueKind::Error,
                );
                VideoUpdate::Failed(err.to_string())
            }
        };
    }

    async fn sync_backend_config(&mut self, new_cfg: &Config) {
        let old = &self.config.backend.obs;
        let new = &new_cfg.backend.obs;
        if old.auto_match_display_hdr != new.auto_match_display_hdr && new.auto_match_display_hdr {
            self.color_deadline = Some(Instant::now());
        }
        let duration_changed = old.replay_buffer_seconds != new.replay_buffer_seconds;
        let bitrate_changed = old.video_bitrate_kbps != new.video_bitrate_kbps;
        self.backend.sync_config(new_cfg).await;
        if duration_changed {
            (self.ui_tx)(UiCommand::UpdateReplayDuration(new.replay_buffer_seconds));
        }
        if duration_changed
            || bitrate_changed
            || matches!(self.video_update, VideoUpdate::Failed(_))
        {
            self.apply_video_settings().await;
        }
    }

    async fn handle_action(&mut self, action: FlareAction) -> bool {
        match action {
            FlareAction::OpenDashboard => {
                self.open_or_focus_dashboard();
            }
            FlareAction::ApplyConfig(new_cfg) => {
                let mut new_cfg = *new_cfg;
                new_cfg.normalize();
                let hotkeys_changed = new_cfg.hotkeys != self.config.hotkeys;
                let gamebar_override_changed = new_cfg.xbox_share.override_game_bar
                    != self.config.xbox_share.override_game_bar;

                if let Ok(path) = Config::config_path()
                    && let Err(err) = new_cfg.save_to(&path)
                {
                    warn!(error = %err, "Failed to save updated config.toml from Dashboard");
                }
                self.sync_backend_config(&new_cfg).await;
                if hotkeys_changed {
                    (self.ui_tx)(UiCommand::UpdateHotkeys(new_cfg.hotkeys.clone()));
                }
                if gamebar_override_changed {
                    let enable = new_cfg.xbox_share.override_game_bar;
                    let res = if enable {
                        gamebar::apply_override()
                    } else {
                        gamebar::restore_defaults()
                    };
                    if let Err(err) = res {
                        warn!(error = %err, "Failed to update Xbox Game Bar override");
                    }
                }
                self.config = new_cfg;
                self.push_dashboard_snapshot();
            }
            FlareAction::XboxSharePressed => {
                if !self.config.xbox_share.enabled {
                    return true;
                }
                self.share_pressed = true;
                self.share_long_press_fired = false;
                let hold_ms = self.config.xbox_share.long_press_ms.clamp(250, 1500) as u64;
                self.share_hold_deadline = Some(Instant::now() + Duration::from_millis(hold_ms));
            }
            FlareAction::XboxShareReleased => {
                self.share_hold_deadline = None;
                let should_snap = self.config.xbox_share.enabled
                    && self.share_pressed
                    && !self.share_long_press_fired;
                self.share_pressed = false;
                self.share_long_press_fired = false;

                if should_snap {
                    info!("Xbox Share one-click detected -> capturing native AVIF screenshot");
                    self.handle_take_screenshot().await;
                }
            }
            FlareAction::ToggleGameBarOverride => {
                let target = !gamebar::is_overridden();
                let res = if target {
                    gamebar::apply_override()
                } else {
                    gamebar::restore_defaults()
                };
                match res {
                    Ok(()) => {
                        self.config.xbox_share.override_game_bar = target;
                        if let Ok(path) = Config::config_path() {
                            let _ = self.config.save_to(&path);
                        }
                        let active = gamebar::is_overridden();
                        self.push_dashboard_snapshot();
                        let msg = if active {
                            "Game Bar settings updated. Restart Game Bar if needed."
                        } else {
                            "Restored default Windows Xbox Game Bar capture settings."
                        };
                        self.notify("Flare — Xbox Game Bar", msg, CueKind::Status);
                    }
                    Err(err) => {
                        error!(error = %err, "Failed to toggle Xbox Game Bar override");
                        self.notify(
                            "Flare — Game Bar Override Error",
                            &err.to_string(),
                            CueKind::Error,
                        );
                    }
                }
            }
            FlareAction::SaveReplay => {
                if self.in_standby {
                    if self.wake_engine(None).await {
                        self.notify(
                            "Flare — Replay Buffer Started",
                            "Capture engine woke from standby and is now buffering.",
                            CueKind::Status,
                        );
                    }
                    return true;
                }

                let game = detect_active_game();
                let ts = Local::now();
                info!(game = %game, "Saving replay buffer clip");
                self.pending_replays.push_back((game, ts));
                if let Err(err) = self.backend.save_replay().await {
                    self.pending_replays.pop_back();
                    error!(error = %err, "Failed to save replay clip");
                    self.notify("Flare — Replay Failed", &err.to_string(), CueKind::Error);
                }
            }
            FlareAction::ToggleRecording => {
                if self.in_standby && !self.wake_engine(None).await {
                    return true;
                }

                match self.backend.status().await {
                    BackendStatus::Ready {
                        recording_active: true,
                        ..
                    } => {
                        info!("Stopping active recording");
                        if let Err(err) = self.backend.stop_recording().await {
                            error!(error = %err, "Failed to stop recording");
                            self.notify(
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
                        self.standby_deadline = None;
                        let game = detect_active_game();
                        let ts = Local::now();
                        info!(game = %game, "Starting video recording");
                        self.active_recording = Some((game.clone(), ts));
                        match self.backend.start_recording().await {
                            Ok(()) => {
                                self.notify(
                                    "Flare — Recording Started",
                                    &format!("Capturing {game}"),
                                    CueKind::RecordingStarted,
                                );
                            }
                            Err(err) => {
                                self.active_recording = None;
                                error!(error = %err, "Failed to start recording");
                                self.notify(
                                    "Flare — Recording Error",
                                    &err.to_string(),
                                    CueKind::Error,
                                );
                            }
                        }
                    }
                    _ => {
                        self.notify(
                            "Flare — Engine Disconnected",
                            "Capture backend is not connected yet.",
                            CueKind::Error,
                        );
                    }
                }
            }
            FlareAction::TakeScreenshot => {
                self.handle_take_screenshot().await;
            }
            FlareAction::ToggleReplayBuffer => {
                if self.in_standby {
                    self.wake_engine(None).await;
                    return true;
                }

                match self.backend.status().await {
                    BackendStatus::Ready { replay_active, .. } => {
                        let target = !replay_active;
                        if let Err(err) = self.backend.set_replay_buffer(target).await {
                            error!(error = %err, "Failed to toggle replay buffer");
                            self.notify(
                                "Flare — Replay Buffer Error",
                                &err.to_string(),
                                CueKind::Error,
                            );
                        }
                    }
                    _ => {
                        self.reconnect_deadline = None;
                        if let Err(err) = self.backend.start().await {
                            self.notify(
                                "Flare — Reconnect Failed",
                                &err.to_string(),
                                CueKind::Error,
                            );
                        }
                    }
                }
            }
            FlareAction::ToggleEngineStandby => {
                if self.in_standby
                    || matches!(self.backend.status().await, BackendStatus::Disconnected)
                {
                    self.wake_engine(None).await;
                } else {
                    self.enter_standby(true).await;
                }
            }
            FlareAction::ToggleIdleMode => {
                let next_mode = match self.config.idle_mode {
                    IdleMode::AlwaysReady => IdleMode::OnDemand,
                    IdleMode::OnDemand => IdleMode::AlwaysReady,
                };
                self.config.idle_mode = next_mode;
                if let Ok(path) = Config::config_path()
                    && let Err(err) = self.config.save_to(&path)
                {
                    warn!(error = %err, "Failed to persist idle_mode change to config.toml");
                }
                self.push_dashboard_snapshot();

                match next_mode {
                    IdleMode::AlwaysReady => {
                        self.standby_deadline = None;
                        self.notify(
                            "Flare — Always Ready Mode",
                            "Capture engine will stay ready in the background.",
                            CueKind::Status,
                        );
                        if self.in_standby {
                            self.wake_engine(None).await;
                        }
                    }
                    IdleMode::OnDemand => {
                        self.notify(
                            "Flare — On-Demand Mode",
                            "Capture engine wakes automatically for fullscreen games and sleeps when idle.",
                            CueKind::Status,
                        );
                        if !self.in_standby
                            && !matches!(
                                self.backend.status().await,
                                BackendStatus::Ready {
                                    recording_active: true,
                                    ..
                                }
                            )
                        {
                            self.enter_standby(false).await;
                        }
                    }
                }
            }
            FlareAction::ToggleAutoStart => {
                let target = !autostart::is_enabled();
                match autostart::set_enabled(target) {
                    Ok(()) => {
                        self.push_dashboard_snapshot();
                        let msg = if target {
                            "Flare will start automatically when you sign in to Windows."
                        } else {
                            "Removed Flare from Windows startup."
                        };
                        self.notify("Flare — Start with Windows", msg, CueKind::Status);
                    }
                    Err(err) => {
                        error!(error = %err, "Failed to update Windows startup setting");
                        self.notify("Flare — Startup Error", &err.to_string(), CueKind::Error);
                    }
                }
            }
            FlareAction::ForegroundWindowChanged(hwnd) => {
                if self.config.idle_mode != IdleMode::OnDemand
                    || !self.config.on_demand.auto_wake_on_fullscreen_game
                {
                    return true;
                }

                if let Some(game) =
                    detect_fullscreen_game_for_hwnd(hwnd, &self.config.on_demand.extra_game_exes)
                {
                    self.standby_deadline = None;
                    if self.in_standby {
                        info!(game = %game, "Fullscreen game detected; waking On-Demand engine");
                        self.wake_engine(Some(&game)).await;
                    }
                } else if !self.in_standby
                    && self.config.on_demand.standby_timeout_secs > 0
                    && self.standby_deadline.is_none()
                    && matches!(
                        self.backend.status().await,
                        BackendStatus::Ready {
                            recording_active: false,
                            ..
                        }
                    )
                {
                    let timeout = Duration::from_secs(self.config.on_demand.standby_timeout_secs);
                    self.standby_deadline = Some(Instant::now() + timeout);
                }
            }
            FlareAction::DisplayConfigChanged => {
                // Windows can send several notifications while changing display modes.
                self.color_deadline = Some(Instant::now() + Duration::from_millis(800));
            }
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
                    let gamebar_changed = new_cfg.xbox_share.override_game_bar
                        != self.config.xbox_share.override_game_bar;
                    self.sync_backend_config(&new_cfg).await;
                    (self.ui_tx)(UiCommand::UpdateHotkeys(new_cfg.hotkeys.clone()));
                    if gamebar_changed {
                        let res = if new_cfg.xbox_share.override_game_bar {
                            gamebar::apply_override()
                        } else {
                            gamebar::restore_defaults()
                        };
                        if let Err(err) = res {
                            warn!(error = %err, "Failed to update Game Bar override on reload");
                        }
                    }
                    self.config = new_cfg;
                    if !self.in_standby
                        && self.last_status == BackendStatus::Disconnected
                        && matches!(
                            check_setup_status(&self.config.backend.obs),
                            Ok(SetupStatus::Ready)
                        )
                    {
                        info!("OBS setup is now ready after reload; starting capture engine");
                        let _ = self.wake_engine(None).await;
                    }
                    self.push_dashboard_snapshot();
                    self.notify(
                        "Flare — Config Reloaded",
                        "Updated hotkeys, screenshot, OBS, and idle settings.",
                        CueKind::Status,
                    );
                }
                Err(err) => {
                    error!(error = %err, "Failed to reload config.toml");
                    self.notify("Flare — Config Error", &err.to_string(), CueKind::Error);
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

    async fn handle_xbox_share_long_press(&mut self) {
        self.share_hold_deadline = None;
        if !self.config.xbox_share.enabled || !self.share_pressed || self.share_long_press_fired {
            return;
        }
        self.share_long_press_fired = true;
        info!("Xbox Share long-press detected -> saving replay buffer clip");
        self.handle_action(FlareAction::SaveReplay).await;
    }

    async fn handle_take_screenshot(&mut self) {
        let started = Instant::now();
        // Reserve space before allocating GPU or CPU frame buffers. Allow one
        // shot to wait behind the active encoder without capturing stale frames.
        let Ok(slot) = self.screenshot_slots.clone().try_acquire_owned() else {
            warn!("Screenshot skipped: both screenshot slots are occupied");
            self.notify(
                "Flare — Screenshot busy",
                "Two screenshots are still saving. Try again shortly.",
                CueKind::Error,
            );
            return;
        };
        let game = detect_active_game();
        let ts = Local::now();
        let out_dir = capture_directory(&self.config, &game);

        if self.config.screenshots.native_hdr_avif {
            let fg_hwnd = current_foreground_hwnd();
            let screenshots = self.config.screenshots.clone();
            let show_preview = self.config.notifications.toast;
            let reserved = reserve_capture_path(&out_dir, ts, "avif");
            info!(
                game = %game,
                path = %reserved.path().display(),
                "Capturing native HDR/SDR AVIF screenshot"
            );

            let capture_res = tokio::task::spawn_blocking(move || {
                capture_native_frame(fg_hwnd, &screenshots, show_preview)
            })
            .await;

            match capture_res {
                Ok(Ok(mut captured)) => {
                    let acquired = Instant::now();
                    self.queue_screenshot(slot, game, move |config| {
                        let dequeued = Instant::now();
                        let preview = if show_preview {
                            Thumbnail::take_from_frame(&mut captured.frame)
                        } else {
                            None
                        };
                        let preview_ms = dequeued.elapsed().as_millis();
                        let saved = encode_and_save_avif(captured, reserved.path(), config)?;
                        tracing::debug!(
                            acquire_ms = acquired.duration_since(started).as_millis(),
                            queue_ms = dequeued.duration_since(acquired).as_millis(),
                            preview_ms,
                            total_ms = started.elapsed().as_millis(),
                            "Native screenshot request to disk"
                        );
                        Ok((saved, preview))
                    });
                    return;
                }
                Ok(Err(err)) => {
                    warn!(error = %err, "Native WGC screenshot failed");
                    let backend_ready = matches!(self.last_status, BackendStatus::Ready { .. });
                    if !self.config.screenshots.fallback_to_backend
                        || self.in_standby
                        || !backend_ready
                    {
                        self.notify(
                            "Flare — Screenshot Failed",
                            &err.to_string(),
                            CueKind::Error,
                        );
                        return;
                    }
                    info!("Falling back to capture backend PNG screenshot");
                }
                Err(join_err) => {
                    error!(error = %join_err, "Native screenshot worker panicked");
                    let backend_ready = matches!(self.last_status, BackendStatus::Ready { .. });
                    if !self.config.screenshots.fallback_to_backend
                        || self.in_standby
                        || !backend_ready
                    {
                        self.notify(
                            "Flare — Screenshot Failed",
                            &join_err.to_string(),
                            CueKind::Error,
                        );
                        return;
                    }
                }
            }
        }

        let staged = reserve_capture_path(&out_dir, ts, "png.tmp");
        info!(game = %game, path = %staged.path().display(), "Taking backend screenshot");
        match self.backend.take_screenshot(staged.path()).await {
            Ok(_) => {
                let png = reserve_capture_path(&out_dir, ts, "png");
                let avif = reserve_capture_path(&out_dir, ts, "avif");
                self.queue_screenshot(slot, game, move |config| {
                    let result =
                        finalize_backend_png(staged.path(), png.path(), avif.path(), config);
                    if let Err(err) = std::fs::remove_file(staged.path())
                        && err.kind() != std::io::ErrorKind::NotFound
                    {
                        warn!(error = %err, "Failed to remove staging PNG");
                    }
                    result.map(|saved| (saved, None))
                });
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(staged.path()).await;
                error!(error = %err, "Failed to take screenshot");
                self.notify(
                    "Flare — Screenshot Failed",
                    &err.to_string(),
                    CueKind::Error,
                );
            }
        }
    }

    fn queue_screenshot(
        &self,
        slot: tokio::sync::OwnedSemaphorePermit,
        game: String,
        save: impl FnOnce(&ScreenshotConfig) -> anyhow::Result<(NativeStillResult, Option<Thumbnail>)>
        + Send
        + 'static,
    ) {
        let config = self.config.screenshots.clone();
        let notifications = self.config.notifications.clone();
        let ui = self.ui_tx.clone();
        // The shutter confirms the frame is in hand. Only the preview confirms a saved file.
        crate::ui::sound::play(&notifications, crate::config::SoundCue::Screenshot);
        let sem = self.screenshot_encode_sem.clone();
        tokio::spawn(async move {
            let Ok(permit) = sem.acquire_owned().await else {
                return;
            };
            let result = tokio::task::spawn_blocking(move || {
                let _guards = (slot, permit);
                save(&config)
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result);
            match result {
                Ok((res, preview)) => {
                    let kind = CaptureKind::Screenshot {
                        hdr: res.is_hdr,
                        width: res.width,
                        height: res.height,
                        bytes: res.bytes_written,
                        preview,
                    };
                    notify::capture_saved(&notifications, &*ui, kind, &game, &res.path).await;
                }
                Err(err) => {
                    error!(error = %err, "Failed to encode/save screenshot");
                    notify::notify_message(
                        &notifications,
                        &*ui,
                        "Flare — Screenshot Encode Failed",
                        &err.to_string(),
                        CueKind::Error,
                    );
                }
            }
        });
    }

    async fn handle_backend_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::StatusChanged(status) => {
                if self.in_standby
                    && matches!(
                        status,
                        BackendStatus::Disconnected | BackendStatus::Ready { .. }
                    )
                {
                    return;
                }
                if matches!(status, BackendStatus::Ready { .. }) {
                    self.reconnect_deadline = None;
                    if matches!(
                        self.video_update,
                        VideoUpdate::OnConnect | VideoUpdate::AfterRecording
                    ) && matches!(
                        status,
                        BackendStatus::Ready {
                            recording_active: false,
                            ..
                        }
                    ) {
                        self.apply_video_settings().await;
                    }
                }
                info!(status = ?status, "Capture backend status changed");
                if matches!(
                    self.last_status,
                    BackendStatus::Ready {
                        recording_active: true,
                        ..
                    }
                ) && matches!(
                    status,
                    BackendStatus::Ready {
                        recording_active: false,
                        ..
                    }
                ) {
                    self.color_deadline = Some(Instant::now() + Duration::from_millis(800));
                }
                self.set_ui_status(status);
            }
            BackendEvent::ConnectionLost => {
                if self.in_standby || !self.config.backend.obs.auto_reconnect {
                    return;
                }
                if self.reconnect_deadline.is_some() {
                    return;
                }
                let delay = reconnect_backoff_delay(1);
                warn!(
                    delay_secs = delay.as_secs(),
                    "Unexpected OBS disconnect; scheduling exponential backoff reconnect"
                );
                self.reconnect_deadline = Some((Instant::now() + delay, 1));
                self.set_ui_status(BackendStatus::Reconnecting {
                    attempt: 1,
                    max_attempts: MAX_RECONNECT_ATTEMPTS,
                });
            }
            BackendEvent::ReplaySaved { path } => {
                if self.pending_replays.len() == 1
                    && self.backend.video_hdr() == Some(!self.last_display.hdr_enabled)
                {
                    self.color_deadline = Some(Instant::now() + Duration::from_millis(800));
                }
                let ui = self.ui_tx.clone();
                let (game, ts) = self
                    .pending_replays
                    .pop_front()
                    .unwrap_or_else(|| (detect_active_game(), Local::now()));
                let out_dir = capture_directory(&self.config, &game);
                let notif_cfg = self.config.notifications.clone();

                tokio::spawn(async move {
                    match organize_capture_async(path, out_dir, ts).await {
                        Ok(dest) => {
                            info!(path = %dest.display(), "Organized replay clip");
                            notify::capture_saved(
                                &notif_cfg,
                                &*ui,
                                CaptureKind::Replay,
                                &game,
                                &dest,
                            )
                            .await;
                        }
                        Err(err) => {
                            error!(error = %err, "Failed to organize replay clip");
                            notify::notify_message(
                                &notif_cfg,
                                &*ui,
                                "Flare — Clip Move Error",
                                &err.to_string(),
                                CueKind::Error,
                            );
                        }
                    }
                });
            }
            BackendEvent::RecordingStopped { path } => {
                // stop_backend may already have moved the same file during standby.
                if self.in_standby && matches!(tokio::fs::try_exists(&path).await, Ok(false)) {
                    return;
                }
                tokio::spawn(self.finish_recording(path));
                self.color_deadline = Some(Instant::now() + Duration::from_millis(800));
            }
            BackendEvent::Error(msg) => {
                warn!(message = %msg, "Capture backend error");
                self.notify("Flare — Backend Error", &msg, CueKind::Error);
            }
        }
    }
}

fn can_switch_color(status: &BackendStatus, recording_started: bool, pending: usize) -> bool {
    !recording_started
        && pending == 0
        && matches!(
            status,
            BackendStatus::Ready {
                recording_active: false,
                ..
            }
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_switch_waits_for_recordings_and_replay_writes() {
        for replay_active in [false, true] {
            let ready = BackendStatus::Ready {
                replay_active,
                recording_active: false,
            };
            assert!(can_switch_color(&ready, false, 0));
            assert!(!can_switch_color(&ready, true, 0));
            assert!(!can_switch_color(&ready, false, 1));
            assert!(!can_switch_color(
                &BackendStatus::Ready {
                    replay_active,
                    recording_active: true
                },
                false,
                0
            ));
        }
        assert!(!can_switch_color(&BackendStatus::Standby, false, 0));
    }

    #[test]
    fn reconnect_backoff_scales_and_caps_at_15s() {
        assert_eq!(reconnect_backoff_delay(1), Duration::from_secs(1));
        assert_eq!(reconnect_backoff_delay(2), Duration::from_secs(2));
        assert_eq!(reconnect_backoff_delay(3), Duration::from_secs(4));
        assert_eq!(reconnect_backoff_delay(4), Duration::from_secs(8));
        assert_eq!(reconnect_backoff_delay(5), Duration::from_secs(15));
        assert_eq!(reconnect_backoff_delay(6), Duration::from_secs(15));
    }
}
