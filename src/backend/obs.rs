use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::obs_audio;
use crate::ui::sound;
use async_trait::async_trait;
use futures_util::StreamExt;
use obws::Client;
use obws::events::{Event, OutputState};
use obws::requests::profiles::SetParameter;
use obws::requests::sources::{SaveScreenshot, SourceId};
use tokio::process::{Child, Command};
use tokio::sync::{RwLock, broadcast};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
};
use windows::core::BOOL;

use crate::backend::native_still::display::query_primary_display_summary;
use crate::backend::obs_setup::{
    is_obs_running, locate_obs_executable, obs_config_dir, sync_encoder_file,
    sync_flare_profile_color_mode, sync_flare_profile_rec_path, sync_flare_profile_replay_buffer,
    sync_flare_profile_video_bitrate,
};
use crate::backend::{BackendError, BackendEvent, BackendStatus, CaptureBackend, VideoUpdate};
use crate::config::{
    Config, ObsConfig, clamp_replay_buffer_seconds, recommended_replay_buffer_ram_mb,
};

/// OBS Studio backend controlled strictly through `obs-websocket` v5 (`obws`).
/// All OBS-specific flags, profile/collection isolation, and WebSocket types stay in this file.
pub struct ObsBackend {
    config: ObsConfig,
    output_dir: Option<PathBuf>,
    client: Arc<RwLock<Option<Arc<Client>>>>,
    obs_child: Option<Child>,
    event_task: Option<JoinHandle<()>>,
    events_tx: broadcast::Sender<BackendEvent>,
    status: Arc<RwLock<BackendStatus>>,
    intentional_stop: Arc<AtomicBool>,
    video_hdr: Option<bool>,
    applied_video: Option<VideoSettings>,
}

impl ObsBackend {
    pub fn new(config: ObsConfig) -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            applied_video: Some(VideoSettings::from(&config)),
            config,
            output_dir: None,
            client: Arc::new(RwLock::new(None)),
            obs_child: None,
            event_task: None,
            events_tx,
            status: Arc::new(RwLock::new(BackendStatus::Disconnected)),
            intentional_stop: Arc::new(AtomicBool::new(false)),
            video_hdr: None,
        }
    }

    pub fn with_output_dir(mut self, output_dir: PathBuf) -> Self {
        self.output_dir = Some(output_dir);
        self
    }

    /// Builds the headless, profile-isolated OBS Studio launch arguments.
    /// Never modifies or overwrites the user's existing OBS profiles or scene collections.
    pub fn build_launch_args(&self) -> Vec<String> {
        vec![
            "--minimize-to-tray".to_string(),
            "--disable-updater".to_string(),
            "--disable-missing-files-check".to_string(),
            "--profile".to_string(),
            self.config.profile.clone(),
            "--collection".to_string(),
            self.config.collection.clone(),
        ]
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
            sync_flare_profile_color_mode(&self.config.profile, display.hdr_enabled)
                .map_err(communication)?;
        }

        if let Some(ref out_dir) = self.output_dir
            && let Err(err) = sync_flare_profile_rec_path(&self.config.profile, out_dir)
        {
            warn!(error = %err, "Failed to sync FlareCapture staging path before launch");
        }

        let replay_sync = sync_flare_profile_replay_buffer(
            &self.config.profile,
            self.config.replay_buffer_seconds,
            self.config.video_bitrate_kbps,
        );
        if let Err(err) = &replay_sync {
            warn!(error = %err, "Failed to sync FlareCapture replay buffer duration before launch");
        }

        let encoder_sync =
            sync_flare_profile_video_bitrate(&self.config.profile, self.config.video_bitrate_kbps);
        if let Err(err) = &encoder_sync {
            warn!(error = %err, "Failed to sync FlareCapture video bitrate before launch");
        }

        let args = self.build_launch_args();

        info!(exe = %exe.display(), args = ?args, "Launching headless OBS Studio");

        let child = Command::new(&exe)
            .args(&args)
            .current_dir(work_dir)
            .spawn()
            .map_err(|e| BackendError::LaunchFailed(e.to_string()))?;

        self.obs_child = Some(child);
        self.applied_video = (replay_sync.is_ok() && encoder_sync.is_ok())
            .then(|| VideoSettings::from(&self.config));
        Ok(())
    }

    async fn require_client(&self) -> Result<Arc<Client>, BackendError> {
        self.client
            .read()
            .await
            .clone()
            .ok_or(BackendError::NotConnected)
    }

    fn spawn_event_listener(&mut self, client: Arc<Client>) {
        if let Some(handle) = self.event_task.take() {
            handle.abort();
        }

        let events_tx = self.events_tx.clone();
        let status_lock = self.status.clone();
        let client_lock = self.client.clone();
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
                    Event::CurrentSceneCollectionChanging { .. } | Event::InputCreated { .. } => {
                        sound::allow_playback(false)
                    }
                    Event::InputMuteStateChanged { id, muted }
                        if (id.name == obs_audio::DESKTOP && !muted)
                            || (id.name == obs_audio::MIX && muted) =>
                    {
                        sound::allow_playback(false)
                    }
                    Event::InputSettingsChanged { id, .. } | Event::InputRemoved { id, .. }
                        if id.name == obs_audio::MIX =>
                    {
                        sound::allow_playback(false)
                    }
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
                    Event::RecordStateChanged {
                        active,
                        state,
                        path,
                    } => {
                        if state == OutputState::Stopping {
                            continue;
                        }
                        let is_recording = active || state == OutputState::Started;
                        let mut guard = status_lock.write().await;
                        let replay_active = match *guard {
                            BackendStatus::Ready { replay_active, .. } => replay_active,
                            _ => false,
                        };
                        let next = BackendStatus::Ready {
                            replay_active,
                            recording_active: is_recording,
                        };
                        *guard = next.clone();
                        drop(guard);
                        let _ = events_tx.send(BackendEvent::StatusChanged(next));

                        if state == OutputState::Stopped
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
                        *client_lock.write().await = None;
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

            // Stream ended (OBS disconnected) — clear dead client immediately
            sound::allow_playback(false);
            *client_lock.write().await = None;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoSettings {
    bitrate: u32,
    seconds: u32,
}

impl From<&ObsConfig> for VideoSettings {
    fn from(config: &ObsConfig) -> Self {
        Self {
            bitrate: config.video_bitrate_kbps,
            seconds: clamp_replay_buffer_seconds(config.replay_buffer_seconds),
        }
    }
}

fn communication(err: impl std::fmt::Display) -> BackendError {
    BackendError::Communication(err.to_string())
}

/// OBS reloads recordEncoder.json when the next replay or recording starts.
/// Do not interrupt a recording or start a buffer the user paused.
async fn apply_live_video(
    client: &Client,
    profile: &str,
    settings: VideoSettings,
    encoder_file: &Path,
) -> Result<VideoUpdate, BackendError> {
    let current = client.profiles().current().await.map_err(communication)?;
    if current != profile {
        return Err(communication(format!(
            "OBS is using {current}. Switch to {profile} before applying video settings."
        )));
    }
    if client
        .recording()
        .status()
        .await
        .map_err(communication)?
        .active
    {
        return Ok(VideoUpdate::AfterRecording);
    }
    let was_active = client
        .replay_buffer()
        .status()
        .await
        .map_err(communication)?;
    let ram_mb = recommended_replay_buffer_ram_mb(settings.seconds, settings.bitrate);
    sync_encoder_file(encoder_file, settings.bitrate).map_err(communication)?;
    for (name, value) in [("RecRBTime", settings.seconds), ("RecRBSize", ram_mb)] {
        client
            .profiles()
            .set_parameter(SetParameter {
                category: "AdvOut",
                name,
                value: Some(&value.to_string()),
            })
            .await
            .map_err(communication)?;
    }
    if was_active {
        // A recording could have started externally during the profile writes.
        if client
            .recording()
            .status()
            .await
            .map_err(communication)?
            .active
        {
            return Ok(VideoUpdate::AfterRecording);
        }
        restart_active_replay(client).await?;
    }
    info!(
        bitrate_kbps = settings.bitrate,
        replay_seconds = settings.seconds,
        ram_cap_mb = ram_mb,
        restarted_buffer = was_active,
        "Applied OBS video settings"
    );
    Ok(VideoUpdate::Current)
}

async fn pause_replay(client: &Client) -> Result<(), BackendError> {
    client.replay_buffer().stop().await.map_err(communication)?;
    // Wait for OBS to finish stopping the replay buffer (draining thousands of frames
    // can take >1s), then pause briefly so OBS finishes tearing down the output before
    // StartReplayBuffer is sent.
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !client
            .replay_buffer()
            .status()
            .await
            .map_err(communication)?
        {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    if client
        .replay_buffer()
        .status()
        .await
        .map_err(communication)?
    {
        return Err(communication("OBS replay buffer did not pause"));
    }
    Ok(())
}

async fn restart_active_replay(client: &Client) -> Result<(), BackendError> {
    pause_replay(client).await?;
    // Retry StartReplayBuffer and verify OBS actually entered the active state
    // (OBS can silently drop a StartReplayBuffer sent right on the Stopping edge).
    let mut restarted = false;
    let mut last_err = None;
    for _ in 0..6 {
        match client.replay_buffer().start().await {
            Ok(()) => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if client.replay_buffer().status().await.unwrap_or(false) {
                    restarted = true;
                    break;
                }
            }
            Err(err) => {
                last_err = Some(err.to_string());
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
    if !restarted {
        let detail = last_err.unwrap_or_else(|| {
            "OBS accepted StartReplayBuffer but replay buffer did not become active".to_string()
        });
        return Err(BackendError::Communication(detail));
    }
    Ok(())
}

fn is_non_transient_ws_error(err: &obws::error::Error) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("4009")
        || msg.contains("authentication")
        || msg.contains("unsupported")
        || msg.contains("version")
}

async fn check_idle_profile(client: &Client) -> Result<(), BackendError> {
    if client.profiles().current().await.map_err(communication)? != "FlareCapture"
        || client
            .scene_collections()
            .current()
            .await
            .map_err(communication)?
            != "FlareCapture"
        || client
            .streaming()
            .status()
            .await
            .map_err(communication)?
            .active
        || client.virtual_cam().status().await.map_err(communication)?
        || client
            .recording()
            .status()
            .await
            .map_err(communication)?
            .active
    {
        return Err(communication(
            "OBS has another active output or profile. Color switch deferred.",
        ));
    }
    Ok(())
}

fn color_mode(format: &str, space: &str) -> Option<bool> {
    match (format, space) {
        ("P010", "2100PQ") => Some(true),
        ("NV12", "709") => Some(false),
        _ => None,
    }
}

async fn profile_hdr(client: &Client) -> Option<bool> {
    let profiles = client.profiles();
    let format = profiles.parameter("Video", "ColorFormat").await.ok()?;
    let space = profiles.parameter("Video", "ColorSpace").await.ok()?;
    color_mode(
        &format.value.or(format.default_value)?,
        &space.value.or(space.default_value)?,
    )
}

#[async_trait]
impl CaptureBackend for ObsBackend {
    async fn start(&mut self) -> Result<(), BackendError> {
        sound::prepare_capture();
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

                if is_non_transient_ws_error(&first_err) {
                    self.set_status(BackendStatus::Disconnected).await;
                    return Err(BackendError::Communication(format!(
                        "OBS WebSocket rejected connection ({first_err})"
                    )));
                }

                let mut spawned_here = false;
                if !is_obs_running() {
                    if let Err(err) = self.spawn_obs_process() {
                        self.set_status(BackendStatus::Disconnected).await;
                        return Err(err);
                    }
                    spawned_here = true;
                } else {
                    info!("OBS Studio process is already running; waiting for WebSocket server");
                }

                // Startup retry window bounded by wall-clock deadline (~15s max)
                let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                let mut connected = None;
                let mut last_err = first_err.to_string();
                let mut attempt = 0u32;
                while tokio::time::Instant::now() < deadline {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    match self.connect_ws().await {
                        Ok(c) => {
                            info!(attempts = attempt, "Connected to OBS WebSocket v5");
                            connected = Some(c);
                            break;
                        }
                        Err(err) => {
                            last_err = err.to_string();
                            if is_non_transient_ws_error(&err) {
                                warn!(error = %last_err, "Stopping OBS connect retries on non-transient error");
                                break;
                            }
                        }
                    }
                }

                match connected {
                    Some(c) => c,
                    None => {
                        if spawned_here && let Some(mut child) = self.obs_child.take() {
                            warn!("Cleaning up Flare-launched OBS process after WebSocket timeout");
                            graceful_shutdown_obs_child(&mut child).await;
                        }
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

        // An attached instance may have started before Windows changed color mode.
        self.video_hdr = profile_hdr(&client).await;
        info!(hdr = ?self.video_hdr, "Connected OBS video color mode");

        // Configure the mix before the very first replay frame.
        if super::obs_setup::uses_local_flare_profile(&self.config) {
            match obs_audio::configure(&client).await {
                Ok(()) => {
                    info!("OBS is excluding Flare notification audio");
                    sound::allow_playback(true);
                }
                Err(err) => {
                    warn!(error=%err,"Cannot verify OBS audio isolation. Suppressing Flare cues for this session")
                }
            }
        }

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

        *self.client.write().await = Some(client.clone());
        self.spawn_event_listener(client);
        self.set_status(BackendStatus::Ready {
            replay_active,
            recording_active,
        })
        .await;

        Ok(())
    }

    async fn stop(&mut self) -> Result<Option<PathBuf>, BackendError> {
        self.intentional_stop.store(true, Ordering::SeqCst);
        self.video_hdr = None;
        let mut stopped_recording_path = None;
        if let Some(client) = self.client.write().await.take() {
            if let Ok(rec) = client.recording().status().await
                && rec.active
                && let Ok(path) = client.recording().stop().await
                && !path.is_empty()
            {
                stopped_recording_path = Some(PathBuf::from(path));
            }
            if let Ok(true) = client.replay_buffer().status().await {
                let _ = client.replay_buffer().stop().await;
            }

            // Wait for OBS outputs (recording & replay buffer) to finish stopping cleanly
            // so OBS will accept a graceful close without prompting or corrupting files.
            for _ in 0..30 {
                let rec_active = client
                    .recording()
                    .status()
                    .await
                    .map(|s| s.active)
                    .unwrap_or(false);
                let rb_active = client.replay_buffer().status().await.unwrap_or(false);
                if !rec_active && !rb_active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        if let Some(handle) = self.event_task.take() {
            handle.abort();
        }

        if self.config.stop_obs_on_exit
            && let Some(mut child) = self.obs_child.take()
        {
            graceful_shutdown_obs_child(&mut child).await;
        }

        self.set_status(BackendStatus::Disconnected).await;
        if !is_obs_running() {
            sound::allow_playback(true);
        }
        Ok(stopped_recording_path)
    }

    async fn status(&self) -> BackendStatus {
        self.status.read().await.clone()
    }

    async fn sync_config(&mut self, cfg: &Config) {
        let out_changed = self.output_dir.as_ref() != Some(&cfg.output_dir);
        self.config = cfg.backend.obs.clone();
        self.output_dir = Some(cfg.output_dir.clone());

        if out_changed {
            if let Err(err) = sync_flare_profile_rec_path(&self.config.profile, &cfg.output_dir) {
                warn!(error = %err, "Failed to sync FlareCapture RecFilePath after output_dir change");
            }
            // If connected to our isolated FlareCapture profile, also update OBS's live RecFilePath
            if let Some(client) = self.client.read().await.clone()
                && let Ok(current) = client.profiles().current().await
                && current == self.config.profile
            {
                let staging = cfg
                    .output_dir
                    .join("_staging")
                    .to_string_lossy()
                    .replace('\\', "/");
                if let Err(err) = client
                    .profiles()
                    .set_parameter(SetParameter {
                        category: "AdvOut",
                        name: "RecFilePath",
                        value: Some(&staging),
                    })
                    .await
                {
                    warn!(error = %err, "Failed to live-update OBS RecFilePath");
                }
            }
        }
    }

    async fn set_replay_buffer(&mut self, enabled: bool) -> Result<(), BackendError> {
        let client = self.require_client().await?;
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

    async fn apply_video_settings(&mut self) -> Result<VideoUpdate, BackendError> {
        let settings = VideoSettings::from(&self.config);
        if Some(settings) == self.applied_video {
            return Ok(VideoUpdate::Current);
        }
        let Some(client) = self.client.read().await.clone() else {
            return Ok(VideoUpdate::OnConnect);
        };
        let encoder_file = obs_config_dir()
            .map_err(communication)?
            .join("basic")
            .join("profiles")
            .join(&self.config.profile)
            .join("recordEncoder.json");
        let result = apply_live_video(&client, &self.config.profile, settings, &encoder_file).await;
        match &result {
            Ok(VideoUpdate::Current) => self.applied_video = Some(settings),
            Err(_) => self.applied_video = None,
            _ => {}
        }
        result
    }

    async fn save_replay(&mut self) -> Result<(), BackendError> {
        let client = self.require_client().await?;
        client
            .replay_buffer()
            .save()
            .await
            .map_err(|e| BackendError::Communication(e.to_string()))?;
        Ok(())
    }

    async fn start_recording(&mut self) -> Result<(), BackendError> {
        let client = self.require_client().await?;
        client
            .recording()
            .start()
            .await
            .map_err(|e| BackendError::Communication(e.to_string()))?;
        Ok(())
    }

    async fn stop_recording(&mut self) -> Result<(), BackendError> {
        let client = self.require_client().await?;
        client
            .recording()
            .stop()
            .await
            .map_err(|e| BackendError::Communication(e.to_string()))?;
        Ok(())
    }

    async fn take_screenshot(&mut self, target_path: &Path) -> Result<PathBuf, BackendError> {
        let client = self.require_client().await?;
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

    fn video_hdr(&self) -> Option<bool> {
        self.video_hdr
    }

    async fn match_display_color(&mut self, hdr: bool) -> Result<(), BackendError> {
        if !self.config.auto_match_display_hdr || self.video_hdr == Some(hdr) {
            return Ok(());
        }
        if !self.config.auto_launch
            || !self.config.stop_obs_on_exit
            || !super::obs_setup::uses_local_flare_profile(&self.config)
            || !matches!(self.obs_child.as_mut().map(Child::try_wait), Some(Ok(None)))
        {
            return Err(communication(
                "Restart the external OBS instance with the matching video color mode.",
            ));
        }
        let client = self.require_client().await?;
        check_idle_profile(&client).await?;
        if profile_hdr(&client).await != Some(!hdr)
            || query_primary_display_summary().hdr_enabled != hdr
        {
            return Err(communication(
                "Display or OBS color mode changed during the switch.",
            ));
        }
        let replay = client
            .replay_buffer()
            .status()
            .await
            .map_err(communication)?;
        if replay && let Err(err) = pause_replay(&client).await {
            if matches!(client.replay_buffer().status().await, Ok(false)) {
                let _ = client.replay_buffer().start().await;
            }
            return Err(err);
        }
        // A recording may have started outside Flare while the buffer drained.
        // Do not use stop(), which finalizes active recordings on application exit.
        if let Err(err) = check_idle_profile(&client).await {
            if replay {
                let _ = client.replay_buffer().start().await;
            }
            return Err(err);
        }
        self.intentional_stop.store(true, Ordering::SeqCst);
        let child = self.obs_child.as_mut().ok_or(BackendError::NotConnected)?;
        graceful_shutdown_obs_child(child).await;
        if !matches!(child.try_wait(), Ok(Some(_))) {
            self.intentional_stop.store(false, Ordering::SeqCst);
            if replay {
                let _ = client.replay_buffer().start().await;
            }
            return Err(communication(
                "OBS did not exit cleanly. Color mode unchanged.",
            ));
        }
        self.obs_child = None;
        if let Some(task) = self.event_task.take() {
            task.abort();
            let _ = task.await;
        }
        *self.client.write().await = None;
        self.video_hdr = None;
        let auto = self.config.auto_start_replay_buffer;
        self.config.auto_start_replay_buffer = replay;
        let result = self.start().await;
        self.config.auto_start_replay_buffer = auto;
        result?;
        if self.video_hdr != Some(hdr) {
            return Err(communication(
                "OBS did not confirm the requested color mode.",
            ));
        }
        if replay
            && !self
                .require_client()
                .await?
                .replay_buffer()
                .status()
                .await
                .map_err(communication)?
        {
            return Err(communication(
                "Color mode changed but replay could not resume.",
            ));
        }
        Ok(())
    }

    fn subscribe_events(&self) -> broadcast::Receiver<BackendEvent> {
        self.events_tx.subscribe()
    }
}

/// Request normal shutdown of our child. OBS owns the final decision if
/// it still has an active output, a confirmation dialog, or pending writes.
async fn graceful_shutdown_obs_child(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    let Some(pid) = child.id() else { return };
    unsafe {
        let _ = EnumWindows(Some(request_obs_close), LPARAM(pid as isize));
    }
    match tokio::time::timeout(Duration::from_secs(8), child.wait()).await {
        Ok(Ok(status)) => info!(pid, ?status, "OBS exited"),
        _ => warn!(pid, "OBS is still running after a normal close request"),
    }
}

unsafe extern "system" fn request_obs_close(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == lparam.0 as u32 {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    BOOL(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "read-only check against an idle local FlareCapture OBS session"]
    async fn live_obs_color_status() {
        let cfg = Config::load_or_create().unwrap().backend.obs;
        assert!(super::super::obs_setup::uses_local_flare_profile(&cfg));
        let backend = ObsBackend::new(cfg);
        let client = backend.connect_ws().await.unwrap();
        let hdr = profile_hdr(&client).await.expect("known OBS color mode");
        println!("OBS HDR: {hdr}");
        check_idle_profile(&client).await.unwrap();
    }

    #[test]
    fn video_color_requires_matching_depth_and_transfer() {
        assert_eq!(color_mode("P010", "2100PQ"), Some(true));
        assert_eq!(color_mode("NV12", "709"), Some(false));
        assert_eq!(color_mode("NV12", "2100PQ"), None);
        assert_eq!(color_mode("P010", "709"), None);
    }

    #[tokio::test]
    async fn color_match_leaves_unmanaged_obs_alone() {
        let mut backend = ObsBackend::new(ObsConfig::default());
        backend.video_hdr = Some(false);
        backend.match_display_color(false).await.unwrap();
        assert!(backend.match_display_color(true).await.is_err());
        backend.config.auto_match_display_hdr = false;
        backend.match_display_color(true).await.unwrap();
        assert_eq!(backend.video_hdr(), Some(false));
    }

    #[tokio::test]
    async fn standby_queues_latest_video_settings_and_cancels_if_reverted() {
        let cfg = ObsConfig::default();
        let mut backend = ObsBackend::new(cfg.clone());
        for kbps in [9_808, 39_808] {
            backend.config.video_bitrate_kbps = kbps;
            assert_eq!(
                backend.apply_video_settings().await.unwrap(),
                VideoUpdate::OnConnect
            );
        }
        backend.config = cfg;
        assert_eq!(
            backend.apply_video_settings().await.unwrap(),
            VideoUpdate::Current
        );
        backend.config.replay_buffer_seconds = 120;
        assert_eq!(
            backend.apply_video_settings().await.unwrap(),
            VideoUpdate::OnConnect
        );
    }

    #[test]
    fn launch_args_use_isolated_profile_and_collection() {
        let backend = ObsBackend::new(ObsConfig::default());
        let args = backend.build_launch_args();

        assert_eq!(
            args,
            vec![
                "--minimize-to-tray",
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
