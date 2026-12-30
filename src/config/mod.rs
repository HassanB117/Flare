use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};

/// Minimum configurable replay buffer duration (15 seconds).
pub const MIN_REPLAY_BUFFER_SECONDS: u32 = 15;
/// Maximum configurable replay buffer duration (15 minutes = 900 seconds).
pub const MAX_REPLAY_BUFFER_SECONDS: u32 = 900;

/// Clamps any replay buffer duration into the supported `[15s, 15m]` range.
pub fn clamp_replay_buffer_seconds(seconds: u32) -> u32 {
    seconds.clamp(MIN_REPLAY_BUFFER_SECONDS, MAX_REPLAY_BUFFER_SECONDS)
}

/// Formats a replay buffer duration cleanly (`"15s"`, `"30s"`, `"2m"`, `"1m 30s"`, `"15m"`).
pub fn format_replay_duration(seconds: u32) -> String {
    let clamped = clamp_replay_buffer_seconds(seconds);
    if clamped < 60 {
        format!("{clamped}s")
    } else if clamped.is_multiple_of(60) {
        format!("{}m", clamped / 60)
    } else {
        format!("{}m {}s", clamped / 60, clamped % 60)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AmdPreset {
    Quality,
    Balanced,
}

pub const VIDEO_FRAME_RATES: [u32; 4] = [30, 60, 90, 120];

pub fn validated_fps(value: u32) -> u32 {
    if VIDEO_FRAME_RATES.contains(&value) {
        value
    } else {
        60
    }
}

pub const AUDIO_KBPS: u32 = 192;
pub const VIDEO_PRESETS: [(&str, u32); 4] = [
    ("Efficient", 22),
    ("Balanced", 20),
    ("High", 18),
    ("Ultra", 16),
];

pub fn clamp_video_cqp(value: u32) -> u32 {
    value.clamp(1, 51)
}

/// CQP has no peak bitrate. Budget for bursts, audio, a two-second GOP and
/// headroom. This is a ceiling on compressed history, not an allocation.
fn replay_budget_mb(seconds: u32, cqp: u32, fps: u32) -> u32 {
    let video_mbps = match cqp {
        0..=15 => 192,
        16..=17 => 128,
        18..=19 => 96,
        20..=21 => 80,
        _ => 64,
    };
    // Keep the existing burst margin at 30/60. High-rate capture gets
    // proportionally more room for video, with the same physical RAM limit.
    let video_mbps = video_mbps * validated_fps(fps).max(60) / 60;
    let duration = clamp_replay_buffer_seconds(seconds) + 2;
    let mb = ((video_mbps * 1000 + AUDIO_KBPS) * duration).div_ceil(8000) + 64;
    mb.div_ceil(64) * 64
}

fn replay_limit_mb(total_mb: u64) -> u32 {
    ((total_mb / 8 / 64 * 64).clamp(128, 8192)) as u32
}

pub fn recommended_replay_buffer_ram_mb(seconds: u32, cqp: u32, fps: u32) -> u32 {
    use std::sync::OnceLock;
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    static LIMIT: OnceLock<u32> = OnceLock::new();
    let limit = LIMIT.get_or_init(|| {
        let mut memory = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: The structure is writable and reports its exact size.
        if unsafe { GlobalMemoryStatusEx(&mut memory) }.is_ok() {
            replay_limit_mb(memory.ullTotalPhys / (1024 * 1024))
        } else {
            1024
        }
    });
    replay_budget_mb(seconds, cqp, fps).min(*limit)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// Root folder where Flare organizes clips, recordings, and screenshots.
    /// Defaults to `<User Videos>\Flare` and can be changed freely by the user.
    pub output_dir: PathBuf,
    /// Create a subfolder for each game or app inside the captures folder.
    pub organize_by_game: bool,
    pub hotkeys: HotkeyConfig,
    pub xbox_share: XboxShareConfig,
    pub notifications: NotificationConfig,
    pub screenshots: ScreenshotConfig,
    pub idle_mode: IdleMode,
    pub on_demand: OnDemandConfig,
    pub backend: BackendConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HotkeyConfig {
    pub save_replay: String,
    pub toggle_recording: String,
    pub screenshot: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct XboxShareConfig {
    /// Listen for the Xbox Series X|S controller Share button (one-click = screenshot,
    /// long-press = save replay buffer) via GameInput + Raw Input HID (0% idle CPU).
    pub enabled: bool,
    /// Suppress Windows Xbox Game Bar capture & controller shortcut via HKCU registry
    /// (zero admin/UAC, reversible anytime) so pressing Share triggers only Flare.
    pub override_game_bar: bool,
    /// Hold duration in milliseconds to trigger Save Replay Buffer instead of Screenshot.
    /// Clamped to `250..=1500` ms (default: 500 ms).
    pub long_press_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NotificationConfig {
    pub toast: bool,
    pub sound: bool,
    pub sound_pack: SoundPack,
    pub volume: u8,
    pub muted_cues: Vec<SoundCue>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SoundPack {
    #[default]
    Minimal,
    Mechanical,
    Digital,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SoundCue {
    Screenshot,
    Replay,
    Start,
    Stop,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum ChromaSubsampling {
    /// 4:2:0 (AV1 Profile 0) — smaller files & widest web/browser compatibility.
    #[serde(rename = "420")]
    Cs420,
    /// 4:4:4 (AV1 Profile 1) — full-resolution chroma for max quality & razor-sharp text/HUDs.
    #[default]
    #[serde(rename = "444")]
    Cs444,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ScreenshotConfig {
    /// Store native RGB as PNG or OpenEXR, or keep the original OBS PNG.
    pub true_lossless: bool,
    /// Use native Windows Graphics Capture for HDR and SDR screenshots.
    pub native_hdr_avif: bool,
    /// Opt in to D3D11 color conversion before CPU readback.
    pub gpu_color_conversion: bool,
    /// Prefer libaom, built in when enabled at compile time or through FFmpeg on PATH.
    pub prefer_libaom: bool,
    /// Highest AVIF quality to try before adapting to the size limit.
    pub quality: u8,
    /// Exclusive file size limit in decimal megabytes, including the container.
    pub max_size_mb: u16,
    /// AV1 encoder speed preset (1 = slowest, 10 = fastest).
    pub speed: u8,
    /// Chroma subsampling ("420" or "444"). Default: "444".
    pub chroma_subsampling: ChromaSubsampling,
    /// Include the mouse cursor in native screenshots. Default: false.
    pub capture_cursor: bool,
    /// Fall back to capture backend PNG screenshot if native capture fails. Default: true.
    pub fallback_to_backend: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum IdleMode {
    /// Keep the capture engine minimized and ready whenever Flare is running.
    #[default]
    AlwaysReady,
    /// Keep only Flare's lightweight tray app running until a game launches or capture is requested.
    OnDemand,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OnDemandConfig {
    /// Automatically wake the capture engine when a fullscreen game enters the foreground
    /// (event-driven via Win32 `EVENT_SYSTEM_FOREGROUND`, zero background polling).
    pub auto_wake_on_fullscreen_game: bool,
    /// Seconds to keep the capture engine warm after leaving a game before returning to standby.
    /// Set to `0` to never auto-sleep once woken.
    pub standby_timeout_secs: u64,
    /// Optional extra executable names (e.g. `"mygame.exe"`) that always wake On-Demand mode
    /// even when running in windowed mode.
    pub extra_game_exes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct BackendConfig {
    pub obs: ObsConfig,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMethod {
    #[default]
    Windows,
    Dxgi,
    Game,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ObsConfig {
    /// Path to obs64.exe.
    pub executable_path: PathBuf,
    /// OBS WebSocket v5 host (local loopback only).
    pub ws_host: String,
    /// OBS WebSocket v5 port (default: 4455).
    pub ws_port: u16,
    /// Optional OBS WebSocket v5 password.
    pub ws_password: Option<String>,
    /// Dedicated isolated OBS profile name (never modifies user's existing profiles).
    pub profile: String,
    /// Dedicated isolated OBS scene collection name.
    pub collection: String,
    /// Launch OBS automatically in the tray if it is not already running.
    pub auto_launch: bool,
    /// Start the replay buffer automatically when launching OBS.
    pub auto_start_replay_buffer: bool,
    /// Shut down OBS cleanly on Flare exit if Flare launched it.
    pub stop_obs_on_exit: bool,
    /// Expected replay buffer duration in seconds (15s–15m, synced live to OBS profile).
    pub replay_buffer_seconds: u32,
    /// OBS quality value. Older bitrate-only configurations inherit Ultra.
    pub video_cqp: u32,
    pub video_fps: u32,
    /// Leave existing OBS preset choices alone until explicitly selected.
    pub amd_preset: Option<AmdPreset>,
    pub capture_method: CaptureMethod,
    /// Automatically sync the isolated `FlareCapture` OBS profile between HDR (`P010` / `2100PQ`)
    /// and SDR (`NV12` / `709`) at launch and after a Windows HDR change once recording and replay saves finish.
    pub auto_match_display_hdr: bool,
    /// Automatically reconnect with exponential backoff if OBS WebSocket drops unexpectedly.
    pub auto_reconnect: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            output_dir: default_output_dir(),
            organize_by_game: true,
            hotkeys: HotkeyConfig::default(),
            xbox_share: XboxShareConfig::default(),
            notifications: NotificationConfig::default(),
            screenshots: ScreenshotConfig::default(),
            idle_mode: IdleMode::default(),
            on_demand: OnDemandConfig::default(),
            backend: BackendConfig::default(),
        }
    }
}

impl Default for XboxShareConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            override_game_bar: false,
            long_press_ms: 500,
        }
    }
}

impl Default for OnDemandConfig {
    fn default() -> Self {
        Self {
            auto_wake_on_fullscreen_game: true,
            standby_timeout_secs: 180,
            extra_game_exes: Vec::new(),
        }
    }
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            save_replay: "Ctrl+Shift+F10".to_string(),
            toggle_recording: "Ctrl+Shift+F9".to_string(),
            screenshot: "Ctrl+Shift+F11".to_string(),
        }
    }
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            toast: true,
            sound: true,
            sound_pack: SoundPack::default(),
            volume: 70,
            muted_cues: Vec::new(),
        }
    }
}

impl ScreenshotConfig {
    pub const MAX_SIZE_MB: u16 = 100;

    pub fn size_limit_bytes(&self) -> usize {
        usize::from(self.max_size_mb.clamp(1, Self::MAX_SIZE_MB)) * 1_000_000
    }
}

impl Default for ScreenshotConfig {
    fn default() -> Self {
        Self {
            true_lossless: false,
            native_hdr_avif: true,
            gpu_color_conversion: false,
            prefer_libaom: true,
            quality: 100,
            max_size_mb: 8,
            speed: 4,
            chroma_subsampling: ChromaSubsampling::Cs444,
            capture_cursor: false,
            fallback_to_backend: true,
        }
    }
}

impl Default for ObsConfig {
    fn default() -> Self {
        Self {
            executable_path: PathBuf::from(r"C:\Program Files\obs-studio\bin\64bit\obs64.exe"),
            ws_host: "127.0.0.1".to_string(),
            ws_port: 4455,
            ws_password: None,
            profile: "FlareCapture".to_string(),
            collection: "FlareCapture".to_string(),
            auto_launch: true,
            auto_start_replay_buffer: true,
            stop_obs_on_exit: true,
            replay_buffer_seconds: 30,
            video_cqp: 16,
            video_fps: 60,
            amd_preset: None,
            capture_method: CaptureMethod::default(),
            auto_match_display_hdr: true,
            auto_reconnect: true,
        }
    }
}

/// Resolves the default captures folder (`%USERPROFILE%\Videos\Flare`).
pub fn default_output_dir() -> PathBuf {
    UserDirs::new()
        .and_then(|dirs| dirs.video_dir().map(|v| v.join("Flare")))
        .unwrap_or_else(|| PathBuf::from("Captures"))
}

impl Config {
    /// Returns `%APPDATA%\Flare\config.toml` (Windows roaming config dir).
    pub fn config_path() -> Result<PathBuf> {
        let proj = ProjectDirs::from("io", "flare", "Flare")
            .context("unable to resolve Windows application config directory")?;
        Ok(proj.config_dir().join("config.toml"))
    }

    /// Loads `config.toml`, creating a default file on first run.
    pub fn load_or_create() -> Result<Self> {
        let path = Self::config_path()?;
        if !path.exists() {
            let cfg = Self::default();
            cfg.save_to(&path)?;
            return Ok(cfg);
        }
        Self::load_from(&path)
    }

    fn load_from(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config at {}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config at {}", path.display()))?;
        cfg.normalize();
        Ok(cfg)
    }

    /// Clamps numeric config fields into their valid operating ranges.
    pub fn normalize(&mut self) {
        self.notifications.volume = self.notifications.volume.min(100);
        self.backend.obs.replay_buffer_seconds =
            clamp_replay_buffer_seconds(self.backend.obs.replay_buffer_seconds);
        self.backend.obs.video_fps = validated_fps(self.backend.obs.video_fps);
        self.backend.obs.video_cqp = clamp_video_cqp(self.backend.obs.video_cqp);
        self.xbox_share.long_press_ms = self.xbox_share.long_press_ms.clamp(250, 1500);
        self.screenshots.quality = self.screenshots.quality.clamp(1, 100);
        self.screenshots.max_size_mb = self
            .screenshots
            .max_size_mb
            .clamp(1, ScreenshotConfig::MAX_SIZE_MB);
        self.screenshots.speed = self.screenshots.speed.clamp(1, 10);
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create config directory {}", parent.display())
            })?;
        }
        let body = toml::to_string_pretty(self).context("failed to serialize config")?;
        fs::write(path, body)
            .with_context(|| format!("failed to write config to {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_toml() {
        let cfg = Config::default();
        let serialized = toml::to_string_pretty(&cfg).expect("serialize");
        let parsed: Config = toml::from_str(&serialized).expect("deserialize");
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn partial_toml_overrides_output_dir_only() {
        let raw = r#"output_dir = "D:\\Captures\\Flare""#;
        let parsed: Config = toml::from_str(raw).expect("parse partial config");
        assert_eq!(parsed.output_dir, PathBuf::from(r"D:\Captures\Flare"));
        assert!(parsed.organize_by_game);
        assert_eq!(parsed.backend.obs.profile, "FlareCapture");
        assert_eq!(parsed.backend.obs.collection, "FlareCapture");
        assert!(!parsed.screenshots.true_lossless);
        assert!(parsed.screenshots.native_hdr_avif);
        assert!(!parsed.screenshots.gpu_color_conversion);
        assert_eq!(
            parsed.screenshots.chroma_subsampling,
            ChromaSubsampling::Cs444
        );
        assert_eq!(parsed.screenshots.quality, 100);
        assert_eq!(parsed.screenshots.speed, 4);
        assert_eq!(parsed.screenshots.size_limit_bytes(), 8_000_000);
        assert_eq!(parsed.backend.obs.video_cqp, 16);
        assert_eq!(parsed.backend.obs.capture_method, CaptureMethod::Windows);
    }

    #[test]
    fn lossless_roundtrip_keeps_avif_preferences() {
        let config: Config =
            toml::from_str("[screenshots]\ntrue_lossless = true\nquality = 72\nmax_size_mb = 2")
                .unwrap();
        let saved: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
        assert!(saved.screenshots.true_lossless);
        assert_eq!(saved.screenshots.quality, 72);
        assert_eq!(saved.screenshots.max_size_mb, 2);
    }

    #[test]
    fn screenshot_config_parses_444_subsampling() {
        let raw = r#"
[screenshots]
quality = 92
speed = 4
chroma_subsampling = "444"
capture_cursor = true
"#;
        let parsed: Config = toml::from_str(raw).expect("parse screenshot overrides");
        assert_eq!(parsed.screenshots.quality, 92);
        assert_eq!(parsed.screenshots.max_size_mb, 8);
        assert_eq!(parsed.screenshots.speed, 4);
        assert_eq!(
            parsed.screenshots.chroma_subsampling,
            ChromaSubsampling::Cs444
        );
        assert!(parsed.screenshots.capture_cursor);
        assert!(parsed.screenshots.native_hdr_avif);
        assert!(!parsed.screenshots.gpu_color_conversion);
    }

    #[test]
    fn replay_duration_clamps_formats_and_sizes_ram() {
        assert_eq!(clamp_replay_buffer_seconds(5), 15);
        assert_eq!(clamp_replay_buffer_seconds(1200), 900);
        assert_eq!(format_replay_duration(15), "15s");
        assert_eq!(format_replay_duration(30), "30s");
        assert_eq!(format_replay_duration(90), "1m 30s");
        assert_eq!(format_replay_duration(300), "5m");
        assert_eq!(format_replay_duration(900), "15m");
        assert_eq!(replay_budget_mb(30, 16, 60), 640);
        assert_eq!(replay_budget_mb(30, 16, 90), 896);
        assert_eq!(replay_budget_mb(30, 16, 120), 1152);
        assert_eq!(replay_limit_mb(16384), 2048);
        assert_eq!(replay_limit_mb(131072), 8192);
        for (_, cqp) in VIDEO_PRESETS {
            let mut previous = 0;
            for seconds in 15..=900 {
                let cap = recommended_replay_buffer_ram_mb(seconds, cqp, 120);
                assert!((128..=8192).contains(&cap));
                assert!(cap >= previous);
                previous = cap;
            }
        }
        assert!(replay_budget_mb(60, 16, 60) > replay_budget_mb(60, 22, 60));
    }

    #[test]
    fn frame_rates_roundtrip_and_default_safely() {
        let mut config: Config = toml::from_str("[backend.obs]").unwrap();
        assert_eq!(config.backend.obs.video_fps, 60);
        for fps in [30, 60, 90, 120, 0, 119, u32::MAX] {
            config.backend.obs.video_fps = fps;
            config.normalize();
            let parsed: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(
                parsed.backend.obs.video_fps,
                if matches!(fps, 30 | 60 | 90 | 120) {
                    fps
                } else {
                    60
                }
            );
        }
    }

    #[test]
    fn migrate_size_presets_and_roundtrip_quality() {
        let raw = "[backend.obs]\nvideo_bitrate_kbps = 9808\nreplay_buffer_seconds = 90";
        let mut cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(cfg.backend.obs.video_cqp, 16);
        assert_eq!(cfg.backend.obs.replay_buffer_seconds, 90);
        for q in [0, 1, 16, 17, 18, 20, 22, 51, u32::MAX] {
            cfg.backend.obs.video_cqp = q;
            cfg.normalize();
            let text = toml::to_string(&cfg).unwrap();
            assert!(!text.contains("video_bitrate_kbps"));
            let parsed: Config = toml::from_str(&text).unwrap();
            assert_eq!(parsed.backend.obs.video_cqp, q.clamp(1, 51));
        }
    }
}
