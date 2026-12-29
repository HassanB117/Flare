//! One-click isolated OBS Studio provisioning (`FlareCapture` profile + scene collection).
//!
//! Safety guarantees:
//! - Never modifies or overwrites any existing user OBS profile or scene collection.
//! - Installs the audio plugin in the shared OBS plugin folder when needed.
//! - If `obs-websocket` is already enabled, preserves the user's port & password and syncs them
//!   into Flare's `config.toml`; otherwise enables local WebSocket v5 with a generated password.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use directories::BaseDirs;
use serde_json::{Value, json};
use tracing::info;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

use super::obs_audio_install;
use crate::config::{
    AUDIO_KBPS, Config, ObsConfig, clamp_replay_buffer_seconds, estimated_video_mb,
    peak_video_kbps, recommended_replay_buffer_ram_mb,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Intel,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecommendedEncoder {
    pub obs_encoder_id: &'static str,
    pub display_name: &'static str,
    pub record_encoder_json: String,
}

#[derive(Debug, Clone)]
pub struct DetectedHardware {
    pub gpu_name: String,
    #[allow(dead_code)]
    pub gpu_vendor: GpuVendor,
    pub encoder: RecommendedEncoder,
    pub display_width: u32,
    pub display_height: u32,
    pub display_hz: u32,
    pub monitor_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SetupPlan {
    pub hardware: DetectedHardware,
    pub obs_exe: PathBuf,
    pub obs_config_dir: PathBuf,
    pub profile_name: String,
    pub collection_name: String,
    pub output_dir: PathBuf,
    pub staging_dir: PathBuf,
    pub replay_buffer_seconds: u32,
    pub video_bitrate_kbps: u32,
    pub ws_existing_enabled: bool,
    pub ws_port: u16,
    pub obs_currently_running: bool,
    pub install_audio_plugin: bool,
    pub audio_plugin_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupStatus {
    Ready,
    NeedsSetup { missing: Vec<String> },
}

/// Locates `%APPDATA%\obs-studio`.
pub fn obs_config_dir() -> Result<PathBuf> {
    let base = BaseDirs::new().context("unable to resolve Windows %APPDATA% directory")?;
    Ok(base.config_dir().join("obs-studio"))
}

/// Attempts to locate `obs64.exe`, preferring the configured path if it exists.
pub fn locate_obs_executable(configured: &Path) -> PathBuf {
    if configured.exists() {
        return configured.to_path_buf();
    }
    let candidates = [
        PathBuf::from(r"C:\Program Files\obs-studio\bin\64bit\obs64.exe"),
        PathBuf::from(r"C:\Program Files (x86)\obs-studio\bin\64bit\obs64.exe"),
    ];
    for candidate in candidates {
        if candidate.exists() {
            return candidate;
        }
    }
    configured.to_path_buf()
}

pub(super) fn uses_local_flare_profile(obs_cfg: &ObsConfig) -> bool {
    obs_cfg.profile == "FlareCapture"
        && obs_cfg.collection == "FlareCapture"
        && matches!(obs_cfg.ws_host.as_str(), "127.0.0.1" | "localhost" | "::1")
}

/// Checks the Flare profile, scene collection, WebSocket and audio plugin.
pub fn check_setup_status(obs_cfg: &ObsConfig) -> Result<SetupStatus> {
    let obs_dir = obs_config_dir()?;
    let mut missing = Vec::new();

    let profile_ini = obs_dir
        .join("basic")
        .join("profiles")
        .join(&obs_cfg.profile)
        .join("basic.ini");
    if !profile_ini.exists() {
        missing.push(format!("OBS profile '{}'", obs_cfg.profile));
    }

    let scene_json = obs_dir
        .join("basic")
        .join("scenes")
        .join(format!("{}.json", obs_cfg.collection));
    if !scene_json.exists() {
        missing.push(format!("OBS scene collection '{}'", obs_cfg.collection));
    }

    let ws_cfg_path = obs_dir
        .join("plugin_config")
        .join("obs-websocket")
        .join("config.json");
    let ws_enabled = fs::read_to_string(&ws_cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("server_enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    if !ws_enabled {
        missing.push("OBS WebSocket v5 enabled".to_string());
    }
    if uses_local_flare_profile(obs_cfg)
        && !obs_audio_install::ready(&locate_obs_executable(&obs_cfg.executable_path))?
    {
        missing.push(obs_audio_install::LABEL.into());
    }

    if missing.is_empty() {
        Ok(SetupStatus::Ready)
    } else {
        Ok(SetupStatus::NeedsSetup { missing })
    }
}

/// Builds a full auto-detected setup plan for user confirmation.
pub fn build_setup_plan(cfg: &Config) -> Result<SetupPlan> {
    let obs_dir = obs_config_dir()?;
    let (gpu_vendor, gpu_name) = detect_primary_gpu();
    let video_bitrate_kbps = cfg.backend.obs.video_bitrate_kbps.clamp(1000, 100_000);
    let encoder = choose_encoder(gpu_vendor, &gpu_name, video_bitrate_kbps);
    let (display_width, display_height, display_hz) = detect_primary_display();
    let monitor_id = crate::backend::native_still::display::query_primary_monitor_device_path();

    let ws_cfg_path = obs_dir
        .join("plugin_config")
        .join("obs-websocket")
        .join("config.json");
    let ws_json = fs::read_to_string(&ws_cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let ws_existing_enabled = ws_json
        .as_ref()
        .and_then(|v| v.get("server_enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    let ws_port = ws_json
        .as_ref()
        .and_then(|v| v.get("server_port").and_then(Value::as_u64))
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(cfg.backend.obs.ws_port);

    let staging_dir = cfg.output_dir.join("_staging");
    let obs_exe = locate_obs_executable(&cfg.backend.obs.executable_path);
    let install_audio_plugin =
        uses_local_flare_profile(&cfg.backend.obs) && !obs_audio_install::ready(&obs_exe)?;
    let audio_plugin_only = install_audio_plugin
        && matches!(check_setup_status(&cfg.backend.obs)?, SetupStatus::NeedsSetup{missing} if missing == [obs_audio_install::LABEL]);

    Ok(SetupPlan {
        hardware: DetectedHardware {
            gpu_name,
            gpu_vendor,
            encoder,
            display_width,
            display_height,
            display_hz,
            monitor_id,
        },
        obs_exe,
        obs_config_dir: obs_dir,
        profile_name: cfg.backend.obs.profile.clone(),
        collection_name: cfg.backend.obs.collection.clone(),
        output_dir: cfg.output_dir.clone(),
        staging_dir,
        replay_buffer_seconds: cfg.backend.obs.replay_buffer_seconds,
        video_bitrate_kbps,
        ws_existing_enabled,
        ws_port,
        obs_currently_running: is_obs_running(),
        install_audio_plugin,
        audio_plugin_only,
    })
}

/// Only display metadata belongs in the setup dialog. Never pass through credentials.
pub fn setup_summary(plan: &SetupPlan) -> Vec<(String, String)> {
    let audio_row = (
        "Capture audio".into(),
        "Install win-capture-audio 2.4.0 to exclude Flare sounds".into(),
    );
    if plan.audio_plugin_only {
        return vec![audio_row];
    }
    let hw = &plan.hardware;
    let socket = if plan.ws_existing_enabled {
        format!("Reuse existing settings on port {}", plan.ws_port)
    } else {
        format!(
            "Enable on 127.0.0.1:{} with a generated password",
            plan.ws_port
        )
    };
    let mut rows = vec![
        ("Graphics card".into(), hw.gpu_name.clone()),
        (
            "Encoder".into(),
            format!(
                "{} · {:.0} MB/min",
                hw.encoder.display_name,
                estimated_video_mb(plan.video_bitrate_kbps, 60)
            ),
        ),
        (
            "Display".into(),
            format!(
                "{} × {} at {} Hz · 60 FPS capture",
                hw.display_width, hw.display_height, hw.display_hz
            ),
        ),
        (
            "Replay buffer".into(),
            format!(
                "{} in memory · Fragmented MP4",
                crate::config::format_replay_duration(plan.replay_buffer_seconds)
            ),
        ),
        (
            "Save location".into(),
            plan.output_dir.display().to_string(),
        ),
        ("OBS WebSocket".into(), socket),
    ];
    if plan.install_audio_plugin {
        rows.push(audio_row);
    }
    rows
}

/// Applies the one-click isolated `FlareCapture` setup and syncs Flare's `ObsConfig`.
pub fn apply_obs_setup(plan: &SetupPlan, obs_cfg: &mut ObsConfig) -> Result<()> {
    if is_obs_running() && !plan.ws_existing_enabled {
        bail!(
            "OBS Studio is currently running. Please close OBS first so Flare can safely enable obs-websocket."
        );
    }
    // Respect protected-folder denials before downloading or changing OBS.
    if !plan.audio_plugin_only {
        fs::create_dir_all(&plan.staging_dir).with_context(|| {
            format!(
                "Could not create {}. Check folder permissions in Windows and review the captures folder in Settings → General before retrying setup.",
                plan.staging_dir.display()
            )
        })?;
    }
    if plan.install_audio_plugin {
        obs_audio_install::install(&plan.obs_exe)?;
    }
    if plan.audio_plugin_only {
        obs_cfg.executable_path = plan.obs_exe.clone();
        sync_existing_websocket_credentials(obs_cfg);
        return Ok(());
    }

    // 1. Write isolated OBS profile (never touches other profiles)
    let profile_dir = plan
        .obs_config_dir
        .join("basic")
        .join("profiles")
        .join(&plan.profile_name);
    fs::create_dir_all(&profile_dir).with_context(|| {
        format!(
            "failed to create OBS profile directory {}",
            profile_dir.display()
        )
    })?;

    let basic_ini = render_basic_ini(plan);
    fs::write(profile_dir.join("basic.ini"), basic_ini)
        .context("failed to write FlareCapture basic.ini")?;
    fs::write(
        profile_dir.join("recordEncoder.json"),
        &plan.hardware.encoder.record_encoder_json,
    )
    .context("failed to write FlareCapture recordEncoder.json")?;

    // 2. Write isolated OBS scene collection (never touches other collections)
    let scenes_dir = plan.obs_config_dir.join("basic").join("scenes");
    fs::create_dir_all(&scenes_dir).with_context(|| {
        format!(
            "failed to create OBS scenes directory {}",
            scenes_dir.display()
        )
    })?;
    let scene_json =
        render_scene_collection_json(&plan.collection_name, plan.hardware.monitor_id.as_deref());
    fs::write(
        scenes_dir.join(format!("{}.json", plan.collection_name)),
        scene_json,
    )
    .context("failed to write FlareCapture scene collection JSON")?;

    // 3. Sync or enable local obs-websocket v5 config
    let ws_dir = plan
        .obs_config_dir
        .join("plugin_config")
        .join("obs-websocket");
    let ws_cfg_path = ws_dir.join("config.json");
    let existing_ws = fs::read_to_string(&ws_cfg_path).ok();
    let generated_pw = generate_ws_password()?;
    let (new_ws_json, synced_port, synced_password, changed) =
        merge_websocket_config(existing_ws.as_deref(), &generated_pw);

    if changed {
        fs::create_dir_all(&ws_dir).with_context(|| {
            format!(
                "failed to create obs-websocket config directory {}",
                ws_dir.display()
            )
        })?;
        fs::write(&ws_cfg_path, new_ws_json)
            .context("failed to write obs-websocket config.json")?;
    }

    // 4. Sync Flare's ObsConfig so Flare connects seamlessly without manual edits
    obs_cfg.executable_path = plan.obs_exe.clone();
    obs_cfg.ws_port = synced_port;
    obs_cfg.ws_password = synced_password;

    info!(
        profile = %plan.profile_name,
        encoder = plan.hardware.encoder.obs_encoder_id,
        resolution = format!("{}x{}", plan.hardware.display_width, plan.hardware.display_height),
        ws_port = obs_cfg.ws_port,
        "Applied one-click FlareCapture OBS setup"
    );

    Ok(())
}

/// Patches `[Video]` `ColorFormat` and `ColorSpace` inside an isolated `FlareCapture` `basic.ini`
/// to match Windows HDR (`P010` / `2100PQ`) or SDR (`NV12` / `709`) without altering other settings.
/// Inserts missing keys if OBS stripped defaults on exit. Returns `(patched_contents, changed)`.
pub fn patch_basic_ini_color_mode(raw: &str, hdr: bool) -> (String, bool) {
    let (target_format, target_space) = if hdr {
        ("P010", "2100PQ")
    } else {
        ("NV12", "709")
    };

    let line_ending = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_newline = raw.ends_with('\n');
    let mut in_video = false;
    let mut saw_video = false;
    let mut saw_format = false;
    let mut saw_space = false;
    let mut changed = false;
    let mut out_lines: Vec<String> = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_video {
                if !saw_format {
                    out_lines.push(format!("ColorFormat={target_format}"));
                    saw_format = true;
                    changed = true;
                }
                if !saw_space {
                    out_lines.push(format!("ColorSpace={target_space}"));
                    saw_space = true;
                    changed = true;
                }
            }
            in_video = trimmed.eq_ignore_ascii_case("[Video]");
            if in_video {
                saw_video = true;
            }
            out_lines.push(line.to_string());
            continue;
        }

        if in_video {
            if let Some(val) = trimmed.strip_prefix("ColorFormat=") {
                saw_format = true;
                if val.trim() != target_format {
                    changed = true;
                }
                out_lines.push(format!("ColorFormat={target_format}"));
                continue;
            }
            if let Some(val) = trimmed.strip_prefix("ColorSpace=") {
                saw_space = true;
                if val.trim() != target_space {
                    changed = true;
                }
                out_lines.push(format!("ColorSpace={target_space}"));
                continue;
            }
        }

        out_lines.push(line.to_string());
    }

    if in_video {
        if !saw_format {
            out_lines.push(format!("ColorFormat={target_format}"));
            changed = true;
        }
        if !saw_space {
            out_lines.push(format!("ColorSpace={target_space}"));
            changed = true;
        }
    } else if !saw_video {
        out_lines.push(String::new());
        out_lines.push("[Video]".to_string());
        out_lines.push(format!("ColorFormat={target_format}"));
        out_lines.push(format!("ColorSpace={target_space}"));
        changed = true;
    }

    let mut joined = out_lines.join(line_ending);
    if trailing_newline {
        joined.push_str(line_ending);
    }
    (joined, changed)
}

/// Syncs ONLY the isolated `FlareCapture` profile's `basic.ini` color mode (`P010`/`2100PQ` vs
/// `NV12`/`709`) to match the current display HDR state before launching OBS.
pub fn sync_flare_profile_color_mode(profile_name: &str, hdr: bool) -> Result<bool> {
    let obs_dir = obs_config_dir()?;
    let ini_path = obs_dir
        .join("basic")
        .join("profiles")
        .join(profile_name)
        .join("basic.ini");
    if !ini_path.exists() {
        return Ok(false);
    }

    let raw = fs::read_to_string(&ini_path)
        .with_context(|| format!("failed to read {}", ini_path.display()))?;
    let (patched, changed) = patch_basic_ini_color_mode(&raw, hdr);
    if changed {
        fs::write(&ini_path, patched)
            .with_context(|| format!("failed to update {}", ini_path.display()))?;
        info!(
            profile = profile_name,
            mode = if hdr {
                "HDR (P010 / 2100PQ)"
            } else {
                "SDR (NV12 / 709)"
            },
            "Synced isolated FlareCapture OBS profile color space to display"
        );
    }
    Ok(changed)
}

/// Patches `[AdvOut]` `RecRBTime` and `RecRBSize` inside an isolated `FlareCapture` `basic.ini`
/// without modifying any other section or key. Inserts missing keys if absent.
pub fn patch_basic_ini_replay_buffer(raw: &str, seconds: u32, max_ram_mb: u32) -> (String, bool) {
    let clamped_secs = clamp_replay_buffer_seconds(seconds);
    let target_time = clamped_secs.to_string();
    let target_size = max_ram_mb.to_string();

    let line_ending = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_newline = raw.ends_with('\n');
    let mut in_adv_out = false;
    let mut saw_adv_out = false;
    let mut saw_time = false;
    let mut saw_size = false;
    let mut changed = false;
    let mut out_lines: Vec<String> = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_adv_out {
                if !saw_time {
                    out_lines.push(format!("RecRBTime={target_time}"));
                    saw_time = true;
                    changed = true;
                }
                if !saw_size {
                    out_lines.push(format!("RecRBSize={target_size}"));
                    saw_size = true;
                    changed = true;
                }
            }
            in_adv_out = trimmed.eq_ignore_ascii_case("[AdvOut]");
            if in_adv_out {
                saw_adv_out = true;
            }
            out_lines.push(line.to_string());
            continue;
        }

        if in_adv_out {
            if let Some(val) = trimmed.strip_prefix("RecRBTime=") {
                saw_time = true;
                if val.trim() != target_time {
                    changed = true;
                }
                out_lines.push(format!("RecRBTime={target_time}"));
                continue;
            }
            if let Some(val) = trimmed.strip_prefix("RecRBSize=") {
                saw_size = true;
                if val.trim() != target_size {
                    changed = true;
                }
                out_lines.push(format!("RecRBSize={target_size}"));
                continue;
            }
        }

        out_lines.push(line.to_string());
    }

    if in_adv_out {
        if !saw_time {
            out_lines.push(format!("RecRBTime={target_time}"));
            changed = true;
        }
        if !saw_size {
            out_lines.push(format!("RecRBSize={target_size}"));
            changed = true;
        }
    } else if !saw_adv_out {
        out_lines.push(String::new());
        out_lines.push("[AdvOut]".to_string());
        out_lines.push(format!("RecRBTime={target_time}"));
        out_lines.push(format!("RecRBSize={target_size}"));
        changed = true;
    }

    let mut joined = out_lines.join(line_ending);
    if trailing_newline {
        joined.push_str(line_ending);
    }
    (joined, changed)
}

/// Patches `[AdvOut]` `RecFilePath` inside an isolated `FlareCapture` `basic.ini`.
pub fn patch_basic_ini_rec_path(raw: &str, staging_dir: &Path) -> (String, bool) {
    let target_path = staging_dir.to_string_lossy().replace('\\', "/");
    let line_ending = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_newline = raw.ends_with('\n');
    let mut in_adv_out = false;
    let mut saw_adv_out = false;
    let mut saw_key = false;
    let mut changed = false;
    let mut out_lines: Vec<String> = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_adv_out && !saw_key {
                out_lines.push(format!("RecFilePath={target_path}"));
                saw_key = true;
                changed = true;
            }
            in_adv_out = trimmed.eq_ignore_ascii_case("[AdvOut]");
            if in_adv_out {
                saw_adv_out = true;
            }
            out_lines.push(line.to_string());
            continue;
        }

        if in_adv_out && let Some(val) = trimmed.strip_prefix("RecFilePath=") {
            saw_key = true;
            if val.trim() != target_path {
                changed = true;
            }
            out_lines.push(format!("RecFilePath={target_path}"));
            continue;
        }

        out_lines.push(line.to_string());
    }

    if in_adv_out && !saw_key {
        out_lines.push(format!("RecFilePath={target_path}"));
        changed = true;
    } else if !saw_adv_out {
        out_lines.push(String::new());
        out_lines.push("[AdvOut]".to_string());
        out_lines.push(format!("RecFilePath={target_path}"));
        changed = true;
    }

    let mut joined = out_lines.join(line_ending);
    if trailing_newline {
        joined.push_str(line_ending);
    }
    (joined, changed)
}

/// Syncs ONLY the isolated `FlareCapture` profile's `RecFilePath` to `<output_dir>/_staging`
/// and creates `_staging` so OBS always stages recordings/replays on the same volume.
pub fn sync_flare_profile_rec_path(profile_name: &str, output_dir: &Path) -> Result<bool> {
    let staging_dir = output_dir.join("_staging");
    fs::create_dir_all(&staging_dir)
        .with_context(|| format!("failed to create staging folder {}", staging_dir.display()))?;

    let obs_dir = obs_config_dir()?;
    let ini_path = obs_dir
        .join("basic")
        .join("profiles")
        .join(profile_name)
        .join("basic.ini");
    if !ini_path.exists() {
        return Ok(false);
    }

    let raw = fs::read_to_string(&ini_path)
        .with_context(|| format!("failed to read {}", ini_path.display()))?;
    let (patched, changed) = patch_basic_ini_rec_path(&raw, &staging_dir);
    if changed {
        fs::write(&ini_path, patched)
            .with_context(|| format!("failed to update {}", ini_path.display()))?;
        info!(
            profile = profile_name,
            staging = %staging_dir.display(),
            "Synced isolated FlareCapture OBS RecFilePath"
        );
    }
    Ok(changed)
}

/// Syncs ONLY the isolated `FlareCapture` profile's `basic.ini` replay buffer duration
/// (`RecRBTime`) and scaled RAM ceiling (`RecRBSize`) for durations between 15s and 15m.
pub fn sync_flare_profile_replay_buffer(
    profile_name: &str,
    seconds: u32,
    bitrate_kbps: u32,
) -> Result<bool> {
    let obs_dir = obs_config_dir()?;
    let ini_path = obs_dir
        .join("basic")
        .join("profiles")
        .join(profile_name)
        .join("basic.ini");
    if !ini_path.exists() {
        return Ok(false);
    }

    let clamped = clamp_replay_buffer_seconds(seconds);
    let ram_mb = recommended_replay_buffer_ram_mb(clamped, bitrate_kbps);
    let raw = fs::read_to_string(&ini_path)
        .with_context(|| format!("failed to read {}", ini_path.display()))?;
    let (patched, changed) = patch_basic_ini_replay_buffer(&raw, clamped, ram_mb);
    if changed {
        fs::write(&ini_path, patched)
            .with_context(|| format!("failed to update {}", ini_path.display()))?;
        info!(
            profile = profile_name,
            replay_seconds = clamped,
            ram_cap_mb = ram_mb,
            "Synced isolated FlareCapture OBS replay buffer duration"
        );
    }
    Ok(changed)
}

/// Syncs existing OBS WebSocket port & password into `ObsConfig` if `FlareCapture` was already set up.
pub fn sync_existing_websocket_credentials(obs_cfg: &mut ObsConfig) {
    let Ok(obs_dir) = obs_config_dir() else {
        return;
    };
    let ws_cfg_path = obs_dir
        .join("plugin_config")
        .join("obs-websocket")
        .join("config.json");
    let Ok(raw) = fs::read_to_string(&ws_cfg_path) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    if val.get("server_enabled").and_then(Value::as_bool) != Some(true) {
        return;
    }
    if let Some(port) = val
        .get("server_port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
    {
        obs_cfg.ws_port = port;
    }
    let auth_required = val
        .get("auth_required")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if auth_required {
        if let Some(pw) = val
            .get("server_password")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            obs_cfg.ws_password = Some(pw.to_string());
        }
    } else {
        obs_cfg.ws_password = None;
    }
}

/// Selects the hardware encoder and applies the video-only VBR target.
pub fn choose_encoder(vendor: GpuVendor, gpu_name: &str, bitrate_kbps: u32) -> RecommendedEncoder {
    let bitrate = bitrate_kbps.clamp(1000, 100_000);
    let max_bitrate = peak_video_kbps(bitrate);
    let upper = gpu_name.to_ascii_uppercase();
    match vendor {
        GpuVendor::Amd => {
            let supports_av1 = [
                "RX 9", "RX 8", "RX 7", "9060", "9070", "7600", "7700", "7800", "7900", "RDNA 4",
                "RDNA 3",
            ]
            .iter()
            .any(|needle| upper.contains(needle));

            if supports_av1 {
                RecommendedEncoder {
                    obs_encoder_id: "av1_texture_amf",
                    display_name: "AMD HW AV1",
                    record_encoder_json: serde_json::to_string_pretty(&json!({
                        "rate_control": "VBR",
                        "bitrate": bitrate,
                        "max_bitrate": max_bitrate,
                        "keyint_sec": 2,
                        "preset": "quality",
                        "bf": 2,
                        "profile": "main"
                    }))
                    .expect("valid json"),
                }
            } else {
                RecommendedEncoder {
                    obs_encoder_id: "h265_texture_amf",
                    display_name: "AMD HW H.265 (HEVC)",
                    record_encoder_json: serde_json::to_string_pretty(&json!({
                        "rate_control": "VBR",
                        "bitrate": bitrate,
                        "max_bitrate": max_bitrate,
                        "keyint_sec": 2,
                        "preset": "quality",
                        "profile": "main10"
                    }))
                    .expect("valid json"),
                }
            }
        }
        GpuVendor::Nvidia => {
            let supports_av1 = [
                "RTX 50", "RTX 40", "5090", "5080", "5070", "5060", "4090", "4080", "4070", "4060",
                "4050",
            ]
            .iter()
            .any(|needle| upper.contains(needle));

            if supports_av1 {
                RecommendedEncoder {
                    obs_encoder_id: "jim_av1_nvenc",
                    display_name: "NVIDIA NVENC AV1",
                    record_encoder_json: serde_json::to_string_pretty(&json!({
                        "rate_control": "VBR",
                        "bitrate": bitrate,
                        "max_bitrate": max_bitrate,
                        "keyint_sec": 2,
                        "preset2": "p5",
                        "lookahead": false,
                        "psycho_aq": true
                    }))
                    .expect("valid json"),
                }
            } else {
                RecommendedEncoder {
                    obs_encoder_id: "jim_hevc_nvenc",
                    display_name: "NVIDIA NVENC HEVC",
                    record_encoder_json: serde_json::to_string_pretty(&json!({
                        "rate_control": "VBR",
                        "bitrate": bitrate,
                        "max_bitrate": max_bitrate,
                        "keyint_sec": 2,
                        "preset2": "p5",
                        "profile": "main10",
                        "lookahead": false,
                        "psycho_aq": true
                    }))
                    .expect("valid json"),
                }
            }
        }
        GpuVendor::Intel => {
            let supports_av1 = upper.contains("ARC");
            if supports_av1 {
                RecommendedEncoder {
                    obs_encoder_id: "obs_qsv11_av1",
                    display_name: "Intel QuickSync AV1",
                    record_encoder_json: serde_json::to_string_pretty(&json!({
                        "rate_control": "VBR",
                        "bitrate": bitrate,
                        "max_bitrate": max_bitrate,
                        "keyint_sec": 2,
                        "target_usage": "TU3"
                    }))
                    .expect("valid json"),
                }
            } else {
                RecommendedEncoder {
                    obs_encoder_id: "obs_qsv11_hevc",
                    display_name: "Intel QuickSync HEVC",
                    record_encoder_json: serde_json::to_string_pretty(&json!({
                        "rate_control": "VBR",
                        "bitrate": bitrate,
                        "max_bitrate": max_bitrate,
                        "keyint_sec": 2,
                        "profile": "main10",
                        "target_usage": "TU3"
                    }))
                    .expect("valid json"),
                }
            }
        }
        GpuVendor::Unknown => RecommendedEncoder {
            obs_encoder_id: "obs_x264",
            display_name: "Software x264 (Fallback)",
            record_encoder_json: serde_json::to_string_pretty(&json!({
                "rate_control": "VBR",
                "bitrate": bitrate,
                "keyint_sec": 2,
                "preset": "veryfast"
            }))
            .expect("valid json"),
        },
    }
}

/// Apply video settings on launch, including older Flare AMD AV1 profiles.
pub fn sync_flare_profile_video_bitrate(profile_name: &str, bitrate_kbps: u32) -> Result<bool> {
    let obs_dir = obs_config_dir()?;
    let enc_path = obs_dir
        .join("basic")
        .join("profiles")
        .join(profile_name)
        .join("recordEncoder.json");
    let amd_av1 = profile_name == "FlareCapture"
        && fs::read_to_string(enc_path.with_file_name("basic.ini"))
            .is_ok_and(|ini| uses_amd_av1(&ini));
    update_encoder_file(&enc_path, bitrate_kbps, amd_av1)
}

fn uses_amd_av1(ini: &str) -> bool {
    let mut advanced = false;
    for line in ini.lines().map(str::trim) {
        if line.starts_with('[') {
            advanced = line == "[AdvOut]";
        } else if advanced && let Some(("RecEncoder", value)) = line.split_once('=') {
            return value.trim() == "av1_texture_amf";
        }
    }
    false
}

/// Only change rate control fields. Preserve the configured encoder's other options.
pub(super) fn sync_encoder_file(enc_path: &Path, bitrate_kbps: u32) -> Result<bool> {
    update_encoder_file(enc_path, bitrate_kbps, false)
}

fn update_encoder_file(enc_path: &Path, bitrate_kbps: u32, amd_av1: bool) -> Result<bool> {
    let raw = fs::read_to_string(enc_path)
        .with_context(|| format!("failed to read {}", enc_path.display()))?;
    let mut settings: serde_json::Map<String, Value> =
        serde_json::from_str(&raw).context("Invalid OBS recording encoder settings")?;
    let bitrate = bitrate_kbps.clamp(1000, 100_000);
    let peak = peak_video_kbps(bitrate);
    // OBS checks B-frame support at encoder creation. Preserve explicit user choices.
    let add_b_frames = amd_av1 && !settings.contains_key("bf");
    if !add_b_frames
        && settings.get("rate_control") == Some(&json!("VBR"))
        && settings.get("bitrate") == Some(&json!(bitrate))
        && settings.get("max_bitrate") == Some(&json!(peak))
    {
        return Ok(false);
    }

    if add_b_frames {
        settings.insert("bf".into(), json!(2));
    }
    settings.insert("rate_control".into(), json!("VBR"));
    settings.insert("bitrate".into(), json!(bitrate));
    settings.insert("max_bitrate".into(), json!(peak));
    let tmp = enc_path.with_extension("json.flare-tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&settings)?)?;
    if let Err(err) = fs::rename(&tmp, enc_path) {
        let _ = fs::remove_file(tmp);
        return Err(err).with_context(|| format!("failed to update {}", enc_path.display()));
    }
    info!(
        path = %enc_path.display(),
        bitrate_kbps = bitrate,
        "Synced isolated FlareCapture video encoder target bitrate"
    );
    Ok(true)
}

pub fn render_basic_ini(plan: &SetupPlan) -> String {
    // OBS stores forward slashes in RecFilePath inside basic.ini
    let staging_path = plan.staging_dir.to_string_lossy().replace('\\', "/");
    let fps = plan.hardware.display_hz.clamp(30, 60);

    format!(
        "[General]\r\n\
         Name={profile}\r\n\
         \r\n\
         [Video]\r\n\
         BaseCX={w}\r\n\
         BaseCY={h}\r\n\
         OutputCX={w}\r\n\
         OutputCY={h}\r\n\
         FPSType=1\r\n\
         FPSCommon={fps}\r\n\
         FPSInt={fps}\r\n\
         FPSNum={fps}\r\n\
         FPSDen=1\r\n\
         ScaleType=bicubic\r\n\
         ColorFormat=P010\r\n\
         ColorSpace=2100PQ\r\n\
         ColorRange=Partial\r\n\
         SdrWhiteLevel=300\r\n\
         HdrNominalPeakLevel=1000\r\n\
         \r\n\
         [Output]\r\n\
         Mode=Advanced\r\n\
         \r\n\
         [AdvOut]\r\n\
         RecType=Standard\r\n\
         RecFilePath={staging}\r\n\
         RecEncoder={encoder}\r\n\
         RecFormat2=fragmented_mp4\r\n\
         RecTracks=1\r\n\
         RecSplitFile=false\r\n\
         RecRB=true\r\n\
         RecRBTime={rb_sec}\r\n\
         RecRBSize={rb_ram_mb}\r\n\
         RecRBPrefix=Replay\r\n\
         RecRBSuffix=\r\n\
         Rescale=false\r\n\
         RecRescale=false\r\n\
         Track1Bitrate={AUDIO_KBPS}\r\n\
         Track1Name=Desktop\r\n\
         \r\n\
         [Audio]\r\n\
         SampleRate=48000\r\n\
         ChannelSetup=Stereo\r\n\
         \r\n\
         [BasicWindow]\r\n\
         PreviewEnabled=false\r\n",
        profile = plan.profile_name,
        w = plan.hardware.display_width,
        h = plan.hardware.display_height,
        fps = fps,
        staging = staging_path,
        encoder = plan.hardware.encoder.obs_encoder_id,
        rb_sec = clamp_replay_buffer_seconds(plan.replay_buffer_seconds),
        rb_ram_mb =
            recommended_replay_buffer_ram_mb(plan.replay_buffer_seconds, plan.video_bitrate_kbps),
    )
}

pub fn render_scene_collection_json(collection_name: &str, monitor_id: Option<&str>) -> String {
    let mut monitor_settings = serde_json::Map::new();
    monitor_settings.insert("method".to_string(), json!(2));
    monitor_settings.insert("monitor".to_string(), json!(0));
    monitor_settings.insert("capture_cursor".to_string(), json!(true));
    monitor_settings.insert("force_sdr".to_string(), json!(false));
    if let Some(id) = monitor_id.filter(|s| !s.is_empty()) {
        monitor_settings.insert("monitor_id".to_string(), json!(id));
    }

    let doc = json!({
        "DesktopAudioDevice1": {
            "id": "wasapi_output_capture",
            "name": "Desktop Audio",
            "settings": {
                "device_id": "default"
            },
            "versioned_id": "wasapi_output_capture",
            "volume": 1.0,
            "balance": 0.5,
            "muted": false,
            "mixers": 255
        },
        "current_program_scene": "Capture",
        "current_scene": "Capture",
        "name": collection_name,
        "scene_order": [
            { "name": "Capture" }
        ],
        "sources": [
            {
                "id": "scene",
                "name": "Capture",
                "versioned_id": "scene",
                "settings": {
                    "id_counter": 1,
                    "items": [
                        {
                            "name": "Display Capture",
                            "id": 1,
                            "visible": true,
                            "locked": true,
                            "pos": { "x": 0.0, "y": 0.0 },
                            "scale": { "x": 1.0, "y": 1.0 }
                        }
                    ]
                }
            },
            {
                "id": "monitor_capture",
                "name": "Display Capture",
                "versioned_id": "monitor_capture",
                "settings": Value::Object(monitor_settings)
            }
        ]
    });
    serde_json::to_string_pretty(&doc).expect("valid scene collection json")
}

/// Preserves user's existing enabled `obs-websocket` settings, or enables local WebSocket v5 safely.
/// Returns `(json_body, port, optional_password, file_changed)`.
pub fn merge_websocket_config(
    existing_raw: Option<&str>,
    generated_password: &str,
) -> (String, u16, Option<String>, bool) {
    if let Some(raw) = existing_raw
        && let Ok(mut val) = serde_json::from_str::<Value>(raw)
    {
        let already_enabled = val
            .get("server_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let port = val
            .get("server_port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(4455);

        if already_enabled {
            let auth_required = val
                .get("auth_required")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let password = if auth_required {
                val.get("server_password")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            } else {
                None
            };
            return (raw.to_string(), port, password, false);
        }

        if let Some(obj) = val.as_object_mut() {
            obj.insert("server_enabled".to_string(), json!(true));
            obj.entry("server_port".to_string()).or_insert(json!(4455));
            obj.insert("auth_required".to_string(), json!(true));
            let pw = obj
                .get("server_password")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    obj.insert("server_password".to_string(), json!(generated_password));
                    generated_password.to_string()
                });
            let out = serde_json::to_string_pretty(&val).expect("valid ws json");
            return (out, port, Some(pw), true);
        }
    }

    let fresh = json!({
        "alerts_enabled": false,
        "auth_required": true,
        "first_load": false,
        "server_enabled": true,
        "server_password": generated_password,
        "server_port": 4455
    });
    (
        serde_json::to_string_pretty(&fresh).expect("valid ws json"),
        4455,
        Some(generated_password.to_string()),
        true,
    )
}

/// Detects the primary discrete GPU via DXGI (prefers highest dedicated VRAM, skips software adapters).
fn detect_primary_gpu() -> (GpuVendor, String) {
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return (GpuVendor::Unknown, "Unknown GPU".to_string());
        };

        let mut best: Option<(usize, GpuVendor, String)> = None;
        let mut idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            idx += 1;
            let Ok(desc): Result<DXGI_ADAPTER_DESC1, _> = adapter.GetDesc1() else {
                continue;
            };
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..len])
                .trim()
                .to_string();
            let vendor = match desc.VendorId {
                0x1002 => GpuVendor::Amd,
                0x10DE => GpuVendor::Nvidia,
                0x8086 => GpuVendor::Intel,
                _ => GpuVendor::Unknown,
            };
            let vram = desc.DedicatedVideoMemory;
            if best
                .as_ref()
                .is_none_or(|(best_vram, _, _)| vram > *best_vram)
            {
                best = Some((vram, vendor, name));
            }
        }

        best.map(|(_, v, n)| (v, n))
            .unwrap_or((GpuVendor::Unknown, "Unknown GPU".to_string()))
    }
}

/// Detects the primary monitor's native physical resolution & refresh rate (DPI-unscaled).
fn detect_primary_display() -> (u32, u32, u32) {
    unsafe {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut dm).as_bool()
            && dm.dmPelsWidth > 0
            && dm.dmPelsHeight > 0
        {
            let hz = if dm.dmDisplayFrequency > 0 {
                dm.dmDisplayFrequency
            } else {
                60
            };
            return (dm.dmPelsWidth, dm.dmPelsHeight, hz);
        }
    }
    (1920, 1080, 60)
}

/// Returns true if `obs64.exe` is currently running.
pub fn is_obs_running() -> bool {
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case("obs64.exe") {
                    found = true;
                    break;
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

fn generate_ws_password() -> Result<String> {
    const CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut raw = [0u8; 24];
    unsafe {
        BCryptGenRandom(None, &mut raw, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
            .ok()
            .context("Windows could not generate a secure WebSocket password")?;
    }
    Ok(raw
        .iter()
        .map(|&b| CHARSET[(b as usize) % CHARSET.len()] as char)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_basic_ini_toggles_hdr_and_sdr_preserving_other_keys() {
        let sample = "[General]\r\nName=FlareCapture\r\n\r\n[Video]\r\nBaseCX=2560\r\nColorFormat=P010\r\nColorSpace=2100PQ\r\nColorRange=Partial\r\n\r\n[AdvOut]\r\nRecRB=true\r\n";
        let (sdr, changed_to_sdr) = patch_basic_ini_color_mode(sample, false);
        assert!(changed_to_sdr);
        assert!(sdr.contains("ColorFormat=NV12\r\nColorSpace=709\r\n"));
        assert!(sdr.contains("BaseCX=2560\r\n"));
        assert!(sdr.contains("RecRB=true\r\n"));

        let (_, changed_again) = patch_basic_ini_color_mode(&sdr, false);
        assert!(!changed_again);

        let (hdr, changed_to_hdr) = patch_basic_ini_color_mode(&sdr, true);
        assert!(changed_to_hdr);
        assert_eq!(hdr, sample);
    }

    #[test]
    fn patch_basic_ini_updates_replay_duration_and_ram_cap() {
        let sample = "[General]\r\nName=FlareCapture\r\n\r\n[AdvOut]\r\nRecRB=true\r\nRecRBTime=30\r\nRecRBSize=1024\r\nRecRBPrefix=Replay\r\n";
        let (updated, changed) = patch_basic_ini_replay_buffer(sample, 900, 7680);
        assert!(changed);
        assert!(updated.contains("RecRBTime=900\r\nRecRBSize=7680\r\n"));
        assert!(updated.contains("RecRBPrefix=Replay\r\n"));

        let (_, changed_again) = patch_basic_ini_replay_buffer(&updated, 900, 7680);
        assert!(!changed_again);
    }

    #[test]
    fn live_preset_changes_only_bitrate_fields_and_rejects_invalid_json() {
        let path = PathBuf::from(format!("target/test-encoder-{}.json", std::process::id()));
        fs::write(
            &path,
            r#"{"rate_control":"VBR","bitrate":9808,"preset":"quality","custom":{"value":7}}"#,
        )
        .unwrap();
        assert!(sync_encoder_file(&path, 39808).unwrap());
        let updated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(updated["bitrate"], 39808);
        assert_eq!(updated["max_bitrate"], 59712);
        assert_eq!(updated["preset"], "quality");
        assert_eq!(updated["custom"]["value"], 7);
        assert!(!sync_encoder_file(&path, 39808).unwrap());
        fs::write(&path, "invalid").unwrap();
        assert!(sync_encoder_file(&path, 9808).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "invalid");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn existing_amd_av1_profile_gains_b_frames_without_changing_size() {
        assert!(uses_amd_av1(
            "[AdvOut]\nRecEncoder=av1_texture_amf\n[SimpleOutput]\nRecEncoder=x264"
        ));
        assert!(!uses_amd_av1(
            "[AdvOut]\nRecEncoder=h265_texture_amf\n[SimpleOutput]\nRecEncoder=av1_texture_amf"
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recordEncoder.json");
        fs::write(
            &path,
            r#"{"rate_control":"VBR","bitrate":9808,"max_bitrate":14712}"#,
        )
        .unwrap();
        assert!(!update_encoder_file(&path, 9808, false).unwrap());
        assert!(update_encoder_file(&path, 9808, true).unwrap());
        let updated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(updated["bf"], 2);
        assert_eq!(updated["bitrate"], 9808);
        assert_eq!(updated["max_bitrate"], 14712);
        fs::write(&path, r#"{"bf":0}"#).unwrap();
        update_encoder_file(&path, 9808, true).unwrap();
        let custom: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(custom["bf"], 0);
    }

    #[test]
    fn picks_amd_av1_for_rx_9060_xt() {
        for (mb, target, peak) in [(75, 9808, 14712), (150, 19808, 29712), (300, 39808, 59712)] {
            let enc = choose_encoder(
                GpuVendor::Amd,
                "AMD Radeon RX 9060 XT",
                crate::config::video_kbps_for_target(mb),
            );
            assert_eq!(enc.obs_encoder_id, "av1_texture_amf");
            let json: Value = serde_json::from_str(&enc.record_encoder_json).unwrap();
            assert_eq!(json["rate_control"], "VBR");
            assert_eq!(json["bitrate"], target);
            assert_eq!(json["max_bitrate"], peak);
            assert_eq!(json["preset"], "quality");
            assert_eq!(json["bf"], 2);
        }
    }

    #[test]
    fn picks_nvidia_av1_for_rtx_4080_and_hevc_for_rtx_3080() {
        assert_eq!(
            choose_encoder(GpuVendor::Nvidia, "NVIDIA GeForce RTX 4080", 6500).obs_encoder_id,
            "jim_av1_nvenc"
        );
        assert_eq!(
            choose_encoder(GpuVendor::Nvidia, "NVIDIA GeForce RTX 3080", 6500).obs_encoder_id,
            "jim_hevc_nvenc"
        );
    }

    #[test]
    fn merge_websocket_preserves_existing_enabled_config() {
        let existing = r#"{
            "server_enabled": true,
            "server_port": 4466,
            "auth_required": true,
            "server_password": "keep-my-password"
        }"#;
        let (_, port, pw, changed) = merge_websocket_config(Some(existing), "unused");
        assert!(!changed);
        assert_eq!(port, 4466);
        assert_eq!(pw.as_deref(), Some("keep-my-password"));
    }

    #[test]
    fn merge_websocket_enables_when_disabled_or_missing() {
        let (json_str, port, pw, changed) = merge_websocket_config(None, "gen-pass-123");
        assert!(changed);
        assert_eq!(port, 4455);
        assert_eq!(pw.as_deref(), Some("gen-pass-123"));
        assert!(json_str.contains("\"server_enabled\": true"));
    }

    #[test]
    fn scene_collection_includes_monitor_id_and_centered_audio_balance() {
        let id = r"\\?\DISPLAY#SKG2776#7&346dc8c7&0&UID260#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        let raw = render_scene_collection_json("FlareCapture", Some(id));
        let parsed: Value = serde_json::from_str(&raw).expect("valid scene json");
        assert_eq!(parsed["DesktopAudioDevice1"]["balance"], json!(0.5));
        assert_eq!(parsed["sources"][1]["settings"]["monitor_id"], json!(id));
    }

    #[test]
    fn basic_ini_sets_integer_60fps_for_high_refresh_monitors() {
        let plan = SetupPlan {
            hardware: DetectedHardware {
                gpu_name: "AMD Radeon RX 9060 XT".to_string(),
                gpu_vendor: GpuVendor::Amd,
                encoder: choose_encoder(GpuVendor::Amd, "AMD Radeon RX 9060 XT", 19808),
                display_width: 2560,
                display_height: 1440,
                display_hz: 180,
                monitor_id: None,
            },
            obs_exe: PathBuf::from("obs64.exe"),
            obs_config_dir: PathBuf::from("obs"),
            profile_name: "FlareCapture".to_string(),
            collection_name: "FlareCapture".to_string(),
            output_dir: PathBuf::from("captures"),
            staging_dir: PathBuf::from("captures/_staging"),
            replay_buffer_seconds: 30,
            video_bitrate_kbps: 19808,
            ws_existing_enabled: true,
            ws_port: 4455,
            obs_currently_running: false,
            install_audio_plugin: false,
            audio_plugin_only: false,
        };
        let ini = render_basic_ini(&plan);
        assert!(ini.contains("Track1Bitrate=192\r\n"));
        assert!(ini.contains("RecRBSize=192\r\n"));
        assert!(ini.contains("OutputCX=2560\r\nOutputCY=1440\r\n"));
        assert!(
            setup_summary(&plan)
                .iter()
                .any(|(_, value)| value.contains("150 MB/min"))
        );
        assert!(ini.contains("FPSType=1\r\n"));
        assert!(ini.contains("FPSCommon=60\r\n"));
        assert!(ini.contains("FPSInt=60\r\n"));
        assert!(ini.contains("FPSNum=60\r\n"));
        assert!(ini.contains("FPSDen=1\r\n"));
    }
}
