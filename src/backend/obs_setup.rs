//! One-click isolated OBS Studio provisioning (`FlareCapture` profile + scene collection).
//!
//! Safety guarantees:
//! - Never modifies or overwrites any existing user OBS profile or scene collection.
//! - Installs the audio plugin in the shared OBS plugin folder when needed.
//! - If `obs-websocket` is already enabled, preserves the user's port & password and syncs them
//!   into Flare's `config.toml`; otherwise enables local WebSocket v5 with a generated password.

pub(super) mod profile;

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
    AUDIO_KBPS, AmdPreset, Config, ObsConfig, clamp_replay_buffer_seconds, clamp_video_cqp,
    recommended_replay_buffer_ram_mb, validated_fps,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GpuVendor {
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
    pub video_cqp: u32,
    pub video_fps: u32,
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

pub(crate) fn uses_local_flare_profile(obs_cfg: &ObsConfig) -> bool {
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
    let video_cqp = clamp_video_cqp(cfg.backend.obs.video_cqp);
    let encoder = choose_encoder(gpu_vendor, &gpu_name, video_cqp, cfg.backend.obs.amd_preset);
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
        video_cqp,
        video_fps: validated_fps(cfg.backend.obs.video_fps),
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
                "{} · {} {}",
                hw.encoder.display_name,
                quality_mode(hw.encoder.obs_encoder_id),
                plan.video_cqp
            ),
        ),
        (
            "Display".into(),
            format!(
                "{} × {} at {} Hz · {} FPS capture",
                hw.display_width, hw.display_height, hw.display_hz, plan.video_fps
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

/// Use the same quality mapping for new profiles and existing installations.
pub(super) fn choose_encoder(
    vendor: GpuVendor,
    gpu_name: &str,
    cqp: u32,
    preset: Option<AmdPreset>,
) -> RecommendedEncoder {
    let upper = gpu_name.to_ascii_uppercase();
    let has = |names: &[&str]| names.iter().any(|needle| upper.contains(needle));
    let (id, name, mut settings) = match vendor {
        GpuVendor::Amd => {
            let av1 = has(&[
                "RX 9", "RX 8", "RX 7", "9060", "9070", "7600", "7700", "7800", "7900", "RDNA 4",
                "RDNA 3",
            ]);
            let (id, name) = if av1 {
                ("av1_texture_amf", "AMD HW AV1")
            } else {
                ("h265_texture_amf", "AMD HW H.265 (HEVC)")
            };
            (
                id,
                name,
                json!({"preset":"quality", "profile":if av1 {"main"} else {"main10"}, "pre_analysis":false}),
            )
        }
        GpuVendor::Nvidia => {
            let av1 = has(&[
                "RTX 50", "RTX 40", "5090", "5080", "5070", "5060", "4090", "4080", "4070", "4060",
                "4050",
            ]);
            let (id, name) = if av1 {
                ("obs_nvenc_av1_tex", "NVIDIA NVENC AV1")
            } else {
                ("obs_nvenc_hevc_tex", "NVIDIA NVENC HEVC")
            };
            (
                id,
                name,
                json!({"preset":"p5","lookahead":false,"adaptive_quantization":true}),
            )
        }
        GpuVendor::Intel if upper.contains("ARC") => (
            "obs_qsv11_av1",
            "Intel QuickSync AV1",
            json!({"target_usage":"TU3"}),
        ),
        GpuVendor::Intel => (
            "obs_qsv11_hevc",
            "Intel QuickSync HEVC",
            json!({"target_usage":"TU3","profile":"main10"}),
        ),
        GpuVendor::Unknown => (
            "obs_x264",
            "Software x264 (Fallback)",
            json!({"preset":"veryfast"}),
        ),
    };
    settings["keyint_sec"] = json!(2);
    set_quality(&mut settings, id, cqp, preset).expect("known encoder");
    RecommendedEncoder {
        obs_encoder_id: id,
        display_name: name,
        record_encoder_json: serde_json::to_string_pretty(&settings).expect("valid json"),
    }
}

pub(crate) fn quality_mode(id: &str) -> &'static str {
    if id == "obs_x264" { "CRF" } else { "CQP" }
}

fn set_quality(settings: &mut Value, id: &str, cqp: u32, preset: Option<AmdPreset>) -> Result<()> {
    let map = settings
        .as_object_mut()
        .context("Invalid OBS recording encoder settings")?;
    let q = json!(clamp_video_cqp(cqp));
    match id {
        "obs_x264" => {
            map.insert("crf".into(), q);
        }
        "obs_qsv11" | "obs_qsv11_v2" | "obs_qsv11_av1" | "obs_qsv11_hevc" => {
            // Older Quick Sync encoders read separate I/P/B values.
            for key in ["cqp", "qpi", "qpp", "qpb"] {
                map.insert(key.into(), q.clone());
            }
        }
        "av1_texture_amf" | "h265_texture_amf" | "h264_texture_amf" | "jim_av1_nvenc"
        | "jim_hevc_nvenc" | "jim_nvenc" | "obs_nvenc_av1_tex" | "obs_nvenc_hevc_tex"
        | "obs_nvenc_h264_tex" => {
            map.insert("cqp".into(), q);
            if id == "av1_texture_amf" {
                map.entry("bf").or_insert(json!(2));
            }
        }
        _ => {
            bail!("Unsupported OBS recording encoder {id}. Run Set up OBS to restore FlareCapture.")
        }
    }
    if id.ends_with("_texture_amf") {
        map.entry("keyint_sec").or_insert(json!(2));
        map.insert("pre_analysis".into(), json!(false));
        if let Some(preset) = preset {
            map.insert("preset".into(), json!(preset));
        }
    }
    map.insert("rate_control".into(), json!(quality_mode(id)));
    map.remove("bitrate");
    map.remove("max_bitrate");
    Ok(())
}

fn recording_encoder(ini: &str) -> Option<&str> {
    let mut advanced = false;
    for line in ini.lines().map(str::trim) {
        if line.starts_with('[') {
            advanced = line == "[AdvOut]";
        } else if advanced && let Some(("RecEncoder", value)) = line.split_once('=') {
            return Some(value.trim());
        }
    }
    None
}

pub(super) fn sync_encoder_file(
    enc_path: &Path,
    id: &str,
    cqp: u32,
    preset: Option<AmdPreset>,
    live: bool,
) -> Result<bool> {
    let raw = fs::read_to_string(enc_path)
        .with_context(|| format!("failed to read {}", enc_path.display()))?;
    let mut settings: Value =
        serde_json::from_str(&raw).context("Invalid OBS recording encoder settings")?;
    // AdvancedOutput caches usesBitrate at construction. A running VBR output
    // would ignore RecRBSize even after reloading CQP on a replay restart.
    if live && settings["rate_control"] != quality_mode(id) {
        bail!(
            "Close OBS and relaunch Flare once to enable quality mode and the replay memory limit."
        );
    }
    let original = settings.clone();
    set_quality(&mut settings, id, cqp, preset)?;
    if settings == original {
        return Ok(false);
    }
    replace_encoder_file(enc_path, &serde_json::to_vec_pretty(&settings)?)?;
    info!(encoder = id, cqp, "Synced FlareCapture encoder quality");
    Ok(true)
}

pub(super) fn replace_encoder_file(enc_path: &Path, contents: &[u8]) -> Result<()> {
    let tmp = enc_path.with_extension("json.flare-tmp");
    fs::write(&tmp, contents)?;
    if let Err(err) = fs::rename(&tmp, enc_path) {
        let _ = fs::remove_file(tmp);
        return Err(err).with_context(|| format!("failed to update {}", enc_path.display()));
    }
    Ok(())
}

fn render_basic_ini(plan: &SetupPlan) -> String {
    // OBS stores forward slashes in RecFilePath inside basic.ini
    let staging_path = plan.staging_dir.to_string_lossy().replace('\\', "/");
    let fps = validated_fps(plan.video_fps);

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
            recommended_replay_buffer_ram_mb(plan.replay_buffer_seconds, plan.video_cqp, fps),
    )
}

fn render_scene_collection_json(collection_name: &str, monitor_id: Option<&str>) -> String {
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
fn merge_websocket_config(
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

pub(super) fn generate_ws_password() -> Result<String> {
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
    fn amf_tuning_is_isolated_and_preserves_custom_b_frames() {
        let mut amd = json!({"preset":"speed","bf":0,"pre_analysis":true});
        set_quality(&mut amd, "av1_texture_amf", 16, None).unwrap();
        assert_eq!(amd["preset"], "speed");
        set_quality(&mut amd, "av1_texture_amf", 16, Some(AmdPreset::Balanced)).unwrap();
        assert_eq!(amd["preset"], "balanced");
        assert_eq!(amd["bf"], 0);
        assert_eq!(amd["pre_analysis"], false);
        let mut nv = json!({"preset":"p5"});
        set_quality(&mut nv, "obs_nvenc_av1_tex", 16, Some(AmdPreset::Balanced)).unwrap();
        assert_eq!(nv["preset"], "p5");
        assert!(nv.get("pre_analysis").is_none());
    }

    #[test]
    fn migrate_encoder_before_launch_and_preserve_custom_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recordEncoder.json");
        let raw = r#"{"rate_control":"VBR","bitrate":9808,"max_bitrate":14712,"preset":"quality","custom":{"value":7}}"#;
        fs::write(&path, raw).unwrap();
        let id = recording_encoder(
            "[AdvOut]\nRecEncoder=av1_texture_amf\n[SimpleOutput]\nRecEncoder=x264",
        )
        .unwrap();
        assert!(sync_encoder_file(&path, id, 16, None, true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        assert!(sync_encoder_file(&path, id, 16, None, false).unwrap());
        assert!(!sync_encoder_file(&path, id, 16, None, true).unwrap());
        assert!(sync_encoder_file(&path, id, 19, None, true).unwrap());
        let updated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            updated,
            json!({"rate_control":"CQP","cqp":19,"bf":2,"keyint_sec":2,"pre_analysis":false,"preset":"quality","custom":{"value":7}})
        );
        for invalid in ["invalid", "[]", "null"] {
            fs::write(&path, invalid).unwrap();
            assert!(sync_encoder_file(&path, id, 18, None, false).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
        }
        let mut custom = json!({"bf":0});
        set_quality(&mut custom, id, 16, None).unwrap();
        assert_eq!(custom["bf"], 0);
        assert!(set_quality(&mut custom, "unknown", 16, None).is_err());
    }

    #[test]
    fn sets_quality_for_all_supported_encoders() {
        for (vendor, gpu, id) in [
            (GpuVendor::Amd, "AMD Radeon RX 9060 XT", "av1_texture_amf"),
            (GpuVendor::Amd, "RX 6800", "h265_texture_amf"),
            (GpuVendor::Nvidia, "RTX 4080", "obs_nvenc_av1_tex"),
            (GpuVendor::Nvidia, "RTX 3080", "obs_nvenc_hevc_tex"),
            (GpuVendor::Intel, "Arc", "obs_qsv11_av1"),
            (GpuVendor::Intel, "Xe", "obs_qsv11_hevc"),
            (GpuVendor::Unknown, "", "obs_x264"),
        ] {
            for (_, q) in crate::config::VIDEO_PRESETS {
                let enc = choose_encoder(vendor, gpu, q, None);
                assert_eq!(enc.obs_encoder_id, id);
                let settings: Value = serde_json::from_str(&enc.record_encoder_json).unwrap();
                assert!(settings.get("bitrate").is_none() && settings.get("max_bitrate").is_none());
                if id == "obs_x264" {
                    assert_eq!(settings["rate_control"], "CRF");
                    assert_eq!(settings["crf"], q);
                } else {
                    assert_eq!(settings["rate_control"], "CQP");
                    assert_eq!(settings["cqp"], q);
                }
                if id == "av1_texture_amf" {
                    assert_eq!(settings["preset"], "quality");
                    assert_eq!(settings["pre_analysis"], false);
                    assert_eq!(settings["bf"], 2);
                }
                if vendor == GpuVendor::Intel {
                    for k in ["qpi", "qpp", "qpb"] {
                        assert_eq!(settings[k], q);
                    }
                }
            }
        }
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
                encoder: choose_encoder(GpuVendor::Amd, "AMD Radeon RX 9060 XT", 16, None),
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
            video_cqp: 16,
            video_fps: 60,
            ws_existing_enabled: true,
            ws_port: 4455,
            obs_currently_running: false,
            install_audio_plugin: false,
            audio_plugin_only: false,
        };
        let ini = render_basic_ini(&plan);
        assert!(ini.contains("Track1Bitrate=192\r\n"));
        assert!(ini.contains(&format!(
            "RecRBSize={}\r\n",
            recommended_replay_buffer_ram_mb(30, 16, 60)
        )));
        assert!(ini.contains("OutputCX=2560\r\nOutputCY=1440\r\n"));
        assert!(
            setup_summary(&plan)
                .iter()
                .any(|(_, value)| value.contains("CQP 16"))
        );
        assert!(ini.contains("FPSType=1\r\n"));
        assert!(ini.contains("FPSCommon=60\r\n"));
        assert!(ini.contains("FPSInt=60\r\n"));
        assert!(ini.contains("FPSNum=60\r\n"));
        assert!(ini.contains("FPSDen=1\r\n"));
    }
}
