use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(super) mod capture;
use super::obs_audio;
use crate::config::CaptureMethod;
use crate::ui::sound;
use async_trait::async_trait;
use futures_util::StreamExt;
use obws::Client;
use obws::client::{ConnectConfig, DEFAULT_BROADCAST_CAPACITY, DEFAULT_CONNECT_TIMEOUT};
use obws::events::{Event, OutputState};
use obws::requests::EventSubscription;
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
    is_obs_running, locate_obs_executable, obs_config_dir, profile, replace_encoder_file,
    sync_encoder_file, uses_local_flare_profile,
};
use crate::backend::{BackendError, BackendEvent, BackendStatus, CaptureBackend, VideoUpdate};
use crate::config::{
    AmdPreset, Config, ObsConfig, clamp_replay_buffer_seconds, clamp_video_cqp,
    recommended_replay_buffer_ram_mb, validated_fps,
};

/// OBS Studio backend controlled strictly through `obs-websocket` v5 (`obws`).
/// All OBS-specific flags, profile/collection isolation, and WebSocket types stay in this file.
pub struct ObsBackend {
    config: ObsConfig,
    output_dir: Option<PathBuf>,
    client: Arc<RwLock<Option<Arc<Client>>>>,
    obs_child: Option<Child>,
    event_task: Option<JoinHandle<()>>,
    game_capture: Option<(capture::Pair, JoinHandle<()>)>,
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
            applied_video: None,
            config,
            output_dir: None,
            client: Arc::new(RwLock::new(None)),
            obs_child: None,
            event_task: None,
            game_capture: None,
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
        let game = uses_local_flare_profile(&self.config)
            && self.config.capture_method == CaptureMethod::Game;
        Client::connect_with_config(ConnectConfig {
            host: &self.config.ws_host,
            port: self.config.ws_port,
            password: self.config.ws_password.as_deref(),
            event_subscriptions: game.then_some(
                EventSubscription::ALL | EventSubscription::SCENE_ITEM_TRANSFORM_CHANGED,
            ),
            dangerous: None,
            broadcast_capacity: DEFAULT_BROADCAST_CAPACITY,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        })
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

        let hdr = self
            .config
            .auto_match_display_hdr
            .then(|| query_primary_display_summary().hdr_enabled);
        profile::sync_before_launch(
            &obs_config_dir().map_err(communication)?,
            &self.config,
            self.output_dir.as_deref(),
            hdr,
        )
        .map_err(communication)?;

        let args = self.build_launch_args();

        info!(exe = %exe.display(), args = ?args, "Launching headless OBS Studio");

        let child = Command::new(&exe)
            .args(&args)
            .current_dir(work_dir)
            .spawn()
            .map_err(|e| BackendError::LaunchFailed(e.to_string()))?;

        self.obs_child = Some(child);
        self.applied_video =
            uses_local_flare_profile(&self.config).then(|| VideoSettings::from(&self.config));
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
    fps: u32,
    preset: Option<AmdPreset>,
    cqp: u32,
    seconds: u32,
}

impl From<&ObsConfig> for VideoSettings {
    fn from(config: &ObsConfig) -> Self {
        Self {
            fps: validated_fps(config.video_fps),
            preset: config.amd_preset,
            cqp: clamp_video_cqp(config.video_cqp),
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
    let old_video = client
        .config()
        .video_settings()
        .await
        .map_err(communication)?;
    let fps_changed = !rate_matches(&old_video, settings.fps, 1);
    if fps_changed {
        check_idle_profile(client).await?;
    }
    let ram_mb = recommended_replay_buffer_ram_mb(settings.seconds, settings.cqp, settings.fps);
    let parameter = |name| async move {
        let p = client
            .profiles()
            .parameter("AdvOut", name)
            .await
            .map_err(communication)?;
        p.value
            .or(p.default_value)
            .ok_or_else(|| communication(format!("Missing OBS {name}")))
    };
    let id = parameter("RecEncoder").await?;
    let params = [
        (
            "RecRBTime",
            parameter("RecRBTime").await?,
            settings.seconds.to_string(),
        ),
        (
            "RecRBSize",
            parameter("RecRBSize").await?,
            ram_mb.to_string(),
        ),
    ];
    let old_encoder = std::fs::read(encoder_file).map_err(communication)?;
    let encoder_changed = sync_encoder_file(encoder_file, &id, settings.cqp, settings.preset, true)
        .map_err(communication)?;
    let changed = fps_changed || encoder_changed || params.iter().any(|(_, old, new)| old != new);
    if !changed {
        return Ok(VideoUpdate::Current);
    }
    let mut paused = false;
    let mut attempted_rate = false;
    let result = async {
        if was_active {
            if client
                .recording()
                .status()
                .await
                .map_err(communication)?
                .active
            {
                return Ok(VideoUpdate::AfterRecording);
            }
            pause_replay(client).await?;
            paused = true;
        }
        if fps_changed {
            check_idle_profile(client).await?;
            attempted_rate = true;
            set_rate(client, settings.fps, 1).await?;
        }
        for (name, old, new) in &params {
            if old != new {
                set_output_parameter(client, name, new).await?;
            }
        }
        if was_active {
            start_replay_verified(client).await?;
        }
        Ok::<_, BackendError>(VideoUpdate::Current)
    }
    .await;
    if !matches!(result, Ok(VideoUpdate::Current)) {
        // Attempt each recovery independently. A rejected rate request must
        // not prevent us from resuming an otherwise healthy replay buffer.
        let mut failures = Vec::new();
        if encoder_changed && let Err(err) = replace_encoder_file(encoder_file, &old_encoder) {
            failures.push(format!("encoder settings ({err})"));
        }
        if result.is_err()
            && client
                .profiles()
                .current()
                .await
                .is_ok_and(|p| p == profile)
        {
            if attempted_rate
                && check_idle_profile(client).await.is_ok()
                && !client.config().video_settings().await.is_ok_and(|v| {
                    rate_matches(&v, old_video.fps_numerator, old_video.fps_denominator)
                })
                && let Err(err) =
                    set_rate(client, old_video.fps_numerator, old_video.fps_denominator).await
            {
                failures.push(format!("frame rate ({err})"));
            }
            if paused || !was_active {
                for (name, old, new) in &params {
                    if old != new
                        && let Err(err) = set_output_parameter(client, name, old).await
                    {
                        failures.push(format!("{name} ({err})"));
                    }
                }
            }
            if was_active
                && matches!(client.replay_buffer().status().await, Ok(false))
                && let Err(err) = start_replay_verified(client).await
            {
                failures.push(format!("replay buffer ({err})"));
            }
        }
        if !failures.is_empty() {
            warn!(?result, ?failures, "OBS video settings recovery incomplete");
            return Err(communication(format!(
                "Video change failed. Could not restore {}.",
                failures.join(", ")
            )));
        }
        return result;
    }
    info!(
        fps = settings.fps,
        cqp = settings.cqp,
        replay_seconds = settings.seconds,
        ram_cap_mb = ram_mb,
        restarted_buffer = was_active && changed,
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

fn rate_matches(video: &obws::responses::config::VideoSettings, num: u32, den: u32) -> bool {
    video.fps_denominator != 0
        && den != 0
        && u64::from(video.fps_numerator) * u64::from(den)
            == u64::from(num) * u64::from(video.fps_denominator)
}

async fn set_rate(client: &Client, num: u32, den: u32) -> Result<(), BackendError> {
    client
        .config()
        .set_video_settings(obws::requests::config::SetVideoSettings {
            fps_numerator: Some(num),
            fps_denominator: Some(den),
            ..Default::default()
        })
        .await
        .map_err(communication)?;
    for _ in 0..20 {
        let video = client
            .config()
            .video_settings()
            .await
            .map_err(communication)?;
        if rate_matches(&video, num, den) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(communication(
        "OBS did not confirm the requested frame rate",
    ))
}

async fn set_output_parameter(
    client: &Client,
    name: &str,
    value: &str,
) -> Result<(), BackendError> {
    client
        .profiles()
        .set_parameter(SetParameter {
            category: "AdvOut",
            name,
            value: Some(value),
        })
        .await
        .map_err(communication)
}

/// A successful WebSocket response only acknowledges the request. Creating
/// the 10-bit encoder on a fresh OBS instance can take several hundred ms.
async fn start_replay_verified(client: &Client) -> Result<(), BackendError> {
    let mut last_err = None;
    for attempt in 0..12 {
        if attempt % 4 == 0 {
            last_err = client.replay_buffer().start().await.err();
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        if client
            .replay_buffer()
            .status()
            .await
            .map_err(communication)?
        {
            return Ok(());
        }
    }
    Err(communication(
        last_err.map(|e| e.to_string()).unwrap_or_else(|| {
            "OBS accepted the replay request but the buffer did not become active.".into()
        }),
    ))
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
            "OBS has another active output or profile. Video change deferred.",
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

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CaptureHealth {
    pub stats: obws::responses::general::Stats,
    pub video: obws::responses::config::VideoSettings,
    pub encoder: Option<String>,
    pub cqp: Option<u32>,
    pub replay_limit_mb: Option<u32>,
    pub source: Option<String>,
    pub hdr: Option<bool>,
}

impl CaptureHealth {
    async fn read(client: &Client, cqp: Option<u32>) -> anyhow::Result<Self> {
        let stats = client.general().stats().await?;
        let video = client.config().video_settings().await?;
        let profiles = client.profiles();
        let managed = profiles.current().await? == "FlareCapture";
        let mut health = Self {
            stats,
            video,
            hdr: profile_hdr(client).await,
            ..Default::default()
        };
        if managed {
            health.source = capture::source(client).await.ok();
            health.encoder = profiles
                .parameter("AdvOut", "RecEncoder")
                .await
                .ok()
                .and_then(|p| p.value);
            health.replay_limit_mb = profiles
                .parameter("AdvOut", "RecRBSize")
                .await
                .ok()
                .and_then(|p| p.value?.parse().ok());
            health.cqp = cqp;
        }
        Ok(health)
    }
}

#[async_trait]
impl CaptureBackend for ObsBackend {
    async fn start(&mut self) -> Result<(), BackendError> {
        sound::prepare_capture();
        self.intentional_stop.store(false, Ordering::SeqCst);
        self.applied_video = None;
        if let Some((_, task)) = self.game_capture.take() {
            task.abort();
        }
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
        if uses_local_flare_profile(&self.config) {
            match capture::configure(
                &client,
                self.config.capture_method,
                self.video_hdr == Some(true),
            )
            .await
            {
                Ok(Some(pair)) => match pair.watch(client.clone()) {
                    Ok(task) => self.game_capture = Some((pair, task)),
                    Err(err) => {
                        let _ = pair.restore(&client).await;
                        warn!(%err, "Game capture unavailable");
                    }
                },
                Ok(None) => (),
                Err(err) => warn!(%err, "Could not apply capture method"),
            }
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
            match start_replay_verified(&client).await {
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
        let game = self.game_capture.take().map(|(pair, task)| {
            task.abort();
            pair
        });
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
            if let Some(pair) = game {
                let _ = pair.restore(&client).await;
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

        // The launch path handles offline settings. While connected OBS owns
        // basic.ini, so update the running profile through the WebSocket only.
        if out_changed
            && uses_local_flare_profile(&self.config)
            && let Some(client) = self.client.read().await.clone()
            && client
                .profiles()
                .current()
                .await
                .is_ok_and(|name| name == self.config.profile)
            && client
                .scene_collections()
                .current()
                .await
                .is_ok_and(|name| name == self.config.collection)
        {
            let updated = async {
                let path = profile::staging_path(&cfg.output_dir).map_err(communication)?;
                set_output_parameter(&client, "RecFilePath", &path).await
            }
            .await;
            if let Err(err) = updated {
                warn!(error=%err,"Failed to update live OBS staging path");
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
                .map_err(communication)?;
        } else {
            client.replay_buffer().stop().await.map_err(communication)?;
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
        if !uses_local_flare_profile(&self.config) {
            return Err(communication(
                "Video settings require the local FlareCapture profile.",
            ));
        }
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
        client.replay_buffer().save().await.map_err(communication)?;
        Ok(())
    }

    async fn start_recording(&mut self) -> Result<(), BackendError> {
        let client = self.require_client().await?;
        client.recording().start().await.map_err(communication)?;
        Ok(())
    }

    async fn stop_recording(&mut self) -> Result<(), BackendError> {
        let client = self.require_client().await?;
        client.recording().stop().await.map_err(communication)?;
        Ok(())
    }

    async fn take_screenshot(&mut self, target_path: &Path) -> Result<PathBuf, BackendError> {
        let client = self.require_client().await?;
        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent).map_err(communication)?;
        }

        let scene = client
            .scenes()
            .current_program_scene()
            .await
            .map_err(communication)?;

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
            .map_err(communication)?;

        Ok(target_path.to_path_buf())
    }

    fn health_request(&self) -> futures_util::future::BoxFuture<'static, Option<CaptureHealth>> {
        let clients = self.client.clone();
        let cqp = self.applied_video.map(|v| v.cqp);
        Box::pin(async move {
            let client = clients.read().await.clone()?;
            let health = CaptureHealth::read(&client, cqp).await.ok()?;
            clients
                .read()
                .await
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(&client, c))
                .then_some(health)
        })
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
            || !uses_local_flare_profile(&self.config)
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
mod replay_test;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "read-only check against an idle local FlareCapture OBS session"]
    async fn live_obs_color_status() {
        let cfg = Config::load_or_create().unwrap().backend.obs;
        assert!(uses_local_flare_profile(&cfg));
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
        backend.applied_video = Some(VideoSettings::from(&cfg));
        for cqp in [22, 18] {
            backend.config.video_cqp = cqp;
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
