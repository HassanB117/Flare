use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// Root folder where Flare organizes clips, recordings, and screenshots.
    /// Defaults to `<User Videos>\Flare` and can be changed freely by the user.
    pub output_dir: PathBuf,
    pub hotkeys: HotkeyConfig,
    pub notifications: NotificationConfig,
    pub idle_mode: IdleMode,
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
pub struct NotificationConfig {
    pub toast: bool,
    pub sound: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum IdleMode {
    /// Keep the capture engine minimized and ready whenever Flare is running.
    #[default]
    AlwaysReady,
    /// Keep only Flare's lightweight tray app running until toggled on or a game launches (Phase 3).
    OnDemand,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct BackendConfig {
    pub obs: ObsConfig,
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
    /// Expected replay buffer duration in seconds (informational; configured in OBS profile).
    pub replay_buffer_seconds: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            output_dir: default_output_dir(),
            hotkeys: HotkeyConfig::default(),
            notifications: NotificationConfig::default(),
            idle_mode: IdleMode::default(),
            backend: BackendConfig::default(),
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

    pub fn load_from(path: &PathBuf) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config at {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config at {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save_to(&self, path: &PathBuf) -> Result<()> {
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
        assert_eq!(parsed.backend.obs.profile, "FlareCapture");
        assert_eq!(parsed.backend.obs.collection, "FlareCapture");
    }
}
