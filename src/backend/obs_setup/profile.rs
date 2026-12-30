//! Updating an existing FlareCapture profile. Preserve unrelated OBS settings
//! and comments, including values belonging to other output modes.
use super::{recording_encoder, sync_encoder_file, uses_local_flare_profile};
use crate::config::{
    ObsConfig, clamp_replay_buffer_seconds, recommended_replay_buffer_ram_mb, validated_fps,
};
use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::Path;
use tracing::{info, warn};

/// Keep the file's line endings and final newline. Only replace named keys
/// within the requested section. OBS can omit keys that match its defaults.
fn patch_section(raw: &str, section: &str, fields: &[(&str, String)]) -> String {
    let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<_> = raw.lines().map(str::to_owned).collect();
    let header = format!("[{section}]");
    let start = match lines
        .iter()
        .position(|line| line.trim().eq_ignore_ascii_case(&header))
    {
        Some(i) => i + 1,
        None => {
            if lines.last().is_some_and(|line| !line.is_empty()) {
                lines.push(String::new());
            }
            lines.push(header);
            lines.len()
        }
    };
    let end = (start..lines.len())
        .find(|&i| {
            let line = lines[i].trim();
            line.starts_with('[') && line.ends_with(']')
        })
        .unwrap_or(lines.len());
    let mut missing = Vec::new();
    for (key, value) in fields {
        let mut found = false;
        for line in &mut lines[start..end] {
            if let Some((name, old)) = line.split_once('=')
                && name.trim().eq_ignore_ascii_case(key)
            {
                found = true;
                if old.trim() != value {
                    *line = format!("{key}={value}");
                }
            }
        }
        if !found {
            missing.push(format!("{key}={value}"));
        }
    }
    lines.splice(end..end, missing);
    if raw.ends_with('\n') {
        lines.push(String::new());
    }
    lines.join(newline)
}

fn video_section(raw: &str, fps: u32, hdr: Option<bool>) -> Result<String> {
    ensure!(
        hdr.is_some()
            || raw
                .lines()
                .any(|line| line.trim().eq_ignore_ascii_case("[Video]")),
        "Missing OBS Video section"
    );
    let fps = validated_fps(fps).to_string();
    // OBS stores live rate changes as fractions. Normalize all fields on launch.
    let mut fields = vec![
        ("FPSType", "1".into()),
        ("FPSCommon", fps.clone()),
        ("FPSInt", fps.clone()),
        ("FPSNum", fps),
        ("FPSDen", "1".into()),
    ];
    if let Some(hdr) = hdr {
        let (format, space) = if hdr {
            ("P010", "2100PQ")
        } else {
            ("NV12", "709")
        };
        fields.extend([("ColorFormat", format.into()), ("ColorSpace", space.into())]);
    }
    Ok(patch_section(raw, "Video", &fields))
}

pub fn staging_path(output_dir: &Path) -> Result<String> {
    let staging = output_dir.join("_staging");
    fs::create_dir_all(&staging)
        .with_context(|| format!("failed to create staging folder {}", staging.display()))?;
    Ok(staging.to_string_lossy().replace('\\', "/"))
}

pub fn sync_before_launch(
    root: &Path,
    config: &ObsConfig,
    output: Option<&Path>,
    hdr: Option<bool>,
) -> Result<()> {
    if !uses_local_flare_profile(config) {
        return Ok(());
    }
    let dir = root.join("basic/profiles").join(&config.profile);
    let path = dir.join("basic.ini");
    let raw =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let id = recording_encoder(&raw).context("Missing OBS recording encoder")?;
    let video = video_section(&raw, config.video_fps, hdr)?;
    let seconds = clamp_replay_buffer_seconds(config.replay_buffer_seconds);
    let ram = recommended_replay_buffer_ram_mb(seconds, config.video_cqp, config.video_fps);
    let mut fields = vec![
        ("RecRBTime", seconds.to_string()),
        ("RecRBSize", ram.to_string()),
    ];
    if let Some(output) = output {
        match staging_path(output) {
            Ok(path) => fields.push(("RecFilePath", path)),
            Err(err) => warn!(%err,"Keeping previous OBS staging path"),
        }
    }
    let updated = patch_section(&video, "AdvOut", &fields);
    sync_encoder_file(
        &dir.join("recordEncoder.json"),
        id,
        config.video_cqp,
        config.amd_preset,
        false,
    )?;
    if updated != raw {
        fs::write(&path, updated)
            .with_context(|| format!("failed to update {}", path.display()))?;
        info!(
            fps = config.video_fps,
            replay_seconds = seconds,
            ram_cap_mb = ram,
            ?hdr,
            "Updated FlareCapture profile"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VIDEO_FRAME_RATES;

    #[test]
    fn preserves_color_and_unrelated_fields_at_every_rate() {
        let raw = "[Video]\r\nFPSType=2\r\nFPSNum=60000\r\nFPSDen=1001\r\nColorSpace=2100PQ\r\n[AdvOut]\r\nFPSInt=5\r\n";
        for rate in VIDEO_FRAME_RATES {
            let patched = video_section(raw, rate, None).unwrap();
            assert!(patched.contains("FPSType=1\r\n"));
            assert!(patched.contains(&format!(
                "FPSNum={rate}\r\nFPSDen=1\r\nColorSpace=2100PQ\r\n"
            )));
            assert!(patched.contains(&format!("FPSInt={rate}\r\n")));
            assert!(patched.ends_with("[AdvOut]\r\nFPSInt=5\r\n"));
            assert_eq!(video_section(&patched, rate, None).unwrap(), patched);
        }
        assert!(video_section("[Other]", 120, None).is_err());
    }

    #[test]
    fn color_changes_are_reversible_and_idempotent() {
        let sample = "[General]\r\nName=FlareCapture\r\n\r\n[Video]\r\nBaseCX=2560\r\nColorFormat=P010\r\nColorSpace=2100PQ\r\nColorRange=Partial\r\n\r\n[AdvOut]\r\nRecRB=true\r\n";
        let hdr = video_section(sample, 60, Some(true)).unwrap();
        let sdr = video_section(&hdr, 60, Some(false)).unwrap();
        assert!(sdr.contains("ColorFormat=NV12\r\nColorSpace=709\r\n"));
        assert!(sdr.contains("BaseCX=2560\r\n") && sdr.contains("RecRB=true\r\n"));
        assert_eq!(video_section(&sdr, 60, Some(false)).unwrap(), sdr);
        assert_eq!(video_section(&sdr, 60, Some(true)).unwrap(), hdr);
    }

    #[test]
    fn edits_only_target_keys_and_preserves_newlines() {
        let raw = "[General]\nRecRBSize=1\n[AdvOut]\n; keep\nRecRBTime=30\nRecRBSize=1024\nRecRBPrefix=Replay\n[Other]\nRecRBTime=10";
        let fields = [
            ("RecRBTime", "900".to_owned()),
            ("RecRBSize", "7680".to_owned()),
        ];
        let updated = patch_section(raw, "AdvOut", &fields);
        assert_eq!(
            updated,
            raw.replace(
                "RecRBTime=30\nRecRBSize=1024",
                "RecRBTime=900\nRecRBSize=7680"
            )
        );
        assert_eq!(patch_section(&updated, "AdvOut", &fields), updated);
        let missing = patch_section("[General]\n", "AdvOut", &fields);
        assert_eq!(
            missing,
            "[General]\n\n[AdvOut]\nRecRBTime=900\nRecRBSize=7680\n"
        );
    }

    #[test]
    fn launch_migrates_both_files_without_changing_user_options() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = ObsConfig {
            video_fps: 120,
            replay_buffer_seconds: 1,
            ..Default::default()
        };
        let dir = temp.path().join("basic/profiles/FlareCapture");
        fs::create_dir_all(&dir)?;
        let ini = dir.join("basic.ini");
        let encoder = dir.join("recordEncoder.json");
        fs::write(
            &ini,
            "[Video]\nFPSInt=60\n[AdvOut]\nRecEncoder=av1_texture_amf\nRecFilePath=old\nRecRBPrefix=Custom\n",
        )?;
        fs::write(
            &encoder,
            r#"{"rate_control":"VBR","bitrate":9808,"preset":"balanced","bf":0}"#,
        )?;
        let output = temp.path().join("My clips");
        let sync = || sync_before_launch(temp.path(), &cfg, Some(&output), Some(true));
        sync()?;
        let updated = fs::read_to_string(&ini)?;
        let json = fs::read_to_string(&encoder)?;
        let opts: serde_json::Value = serde_json::from_str(&json)?;
        assert_eq!(opts["rate_control"], "CQP");
        assert!(opts.get("bitrate").is_none());
        assert_eq!(opts["preset"], "balanced");
        assert_eq!(opts["bf"], 0);
        assert!(output.join("_staging").is_dir());
        assert!(updated.contains("My clips/_staging\nRecRBPrefix=Custom"));
        assert!(updated.contains("FPSInt=120\n"));
        assert!(updated.contains("RecRBTime=15\n"));
        assert!(updated.contains(&format!(
            "RecRBSize={}\n",
            recommended_replay_buffer_ram_mb(15, 16, 120)
        )));
        sync()?;
        assert_eq!(fs::read_to_string(&ini)?, updated);
        assert_eq!(fs::read_to_string(&encoder)?, json);
        Ok(())
    }

    #[test]
    fn ignores_custom_and_remote_profiles() {
        let root = tempfile::tempdir().unwrap();
        for cfg in [
            ObsConfig {
                profile: "Personal".into(),
                ..Default::default()
            },
            ObsConfig {
                collection: "Personal".into(),
                ..Default::default()
            },
            ObsConfig {
                ws_host: "remote".into(),
                ..Default::default()
            },
        ] {
            sync_before_launch(root.path(), &cfg, Some(root.path()), Some(true)).unwrap();
            assert_eq!(root.path().read_dir().unwrap().count(), 0);
        }
    }
}
