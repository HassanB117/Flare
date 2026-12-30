use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Local};

use crate::config::Config;
use crate::core::active_game::sanitize_game_name;

const ERROR_NOT_SAME_DEVICE: i32 = 17;

static RESERVED_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn reserved_set() -> &'static Mutex<HashSet<PathBuf>> {
    RESERVED_PATHS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// RAII reservation preventing rapid same-second background screenshot encodes from picking
/// the exact same destination path before Stage 2 writes the file to disk.
pub struct ReservedCapturePath {
    path: PathBuf,
}

impl ReservedCapturePath {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ReservedCapturePath {
    fn drop(&mut self) {
        if let Ok(mut guard) = reserved_set().lock() {
            guard.remove(&self.path);
        }
    }
}

pub fn capture_directory(config: &Config, game_name: &str) -> PathBuf {
    if config.organize_by_game {
        config.output_dir.join(sanitize_game_name(game_name))
    } else {
        config.output_dir.clone()
    }
}

/// Screenshots, replays and recordings share the same reservation set so
/// concurrent saves cannot choose the same timestamped name.
pub fn reserve_capture_path(
    dir: &Path,
    timestamp: DateTime<Local>,
    extension: &str,
) -> ReservedCapturePath {
    let ext = extension.trim_start_matches('.');
    let stem = timestamp.format("%Y-%m-%d_%H-%M-%S");

    let mut guard = reserved_set().lock().unwrap_or_else(|e| e.into_inner());
    let mut path = dir.join(format!("{stem}.{ext}"));
    let mut suffix = 0;
    while guard.contains(&path) || path.exists() {
        suffix += 1;
        path = dir.join(format!("{stem}_{suffix}.{ext}"));
    }
    guard.insert(path.clone());
    ReservedCapturePath { path }
}

/// Moves a staged video into the selected capture directory.
/// Runs blocking filesystem I/O off the Tokio worker pool, retries with backoff when OBS or
/// Windows Defender still holds a file lock, and only falls back to copy+remove across drives.
pub async fn organize_capture_async(
    source_path: PathBuf,
    output_dir: PathBuf,
    timestamp: DateTime<Local>,
) -> Result<PathBuf> {
    const BACKOFF_MS: [u64; 8] = [0, 150, 300, 500, 750, 1000, 1500, 2000];
    let mut last_err = None;
    for delay_ms in BACKOFF_MS {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let src = source_path.clone();
        let out = output_dir.clone();
        let res = tokio::task::spawn_blocking(move || organize_capture(&src, &out, timestamp))
            .await
            .context("organizer worker task panicked")?;
        match res {
            Ok(dest) => return Ok(dest),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to organize capture")))
}

fn organize_capture(
    source_path: &Path,
    output_dir: &Path,
    timestamp: DateTime<Local>,
) -> Result<PathBuf> {
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4");
    let reserved = reserve_capture_path(output_dir, timestamp, ext);
    let dest = reserved.path().to_path_buf();

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create capture directory {}", parent.display()))?;
    }

    // Only touch new files from Flare's private staging folder. The video
    // remains playable as OBS wrote it if the layout or codec differs.
    if ext.eq_ignore_ascii_case("mp4")
        && source_path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "_staging")
    {
        match crate::backend::hdr_video::finalize(source_path) {
            Ok(true) => tracing::info!("Matched MP4 AV1 configuration to the HDR video frames"),
            Ok(false) => {}
            Err(err) => tracing::warn!(error = %err, "Unable to update HDR video metadata"),
        }
    }

    match fs::rename(source_path, &dest) {
        Ok(()) => Ok(dest),
        Err(rename_err) if rename_err.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE) => {
            // Cross-drive move: copy to a sibling `.tmp`, rename atomically, then delete source.
            let tmp_dest = dest.with_extension(format!("{ext}.tmp"));
            fs::copy(source_path, &tmp_dest).with_context(|| {
                format!(
                    "failed to copy capture across drives from {} to {}",
                    source_path.display(),
                    tmp_dest.display()
                )
            })?;
            if let Err(err) = fs::rename(&tmp_dest, &dest) {
                let _ = fs::remove_file(&tmp_dest);
                return Err(err).with_context(|| {
                    format!("failed to finalize cross-drive capture {}", dest.display())
                });
            }
            fs::remove_file(source_path).with_context(|| {
                format!(
                    "failed to remove staging capture {} after cross-drive copy",
                    source_path.display()
                )
            })?;
            Ok(dest)
        }
        Err(rename_err) => Err(rename_err).with_context(|| {
            format!(
                "failed to move capture from {} to {} (may still be locked by OBS/Defender)",
                source_path.display(),
                dest.display()
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn builds_expected_game_timestamp_path() {
        let ts = Local.with_ymd_and_hms(2026, 12, 23, 21, 5, 9).unwrap();
        let config = Config {
            output_dir: PathBuf::from(r"C:\Users\Test\Videos\Flare"),
            ..Config::default()
        };
        let dir = capture_directory(&config, "Hades II");
        let reserved = reserve_capture_path(&dir, ts, "mp4");
        assert_eq!(
            reserved.path(),
            PathBuf::from(r"C:\Users\Test\Videos\Flare\Hades II\2026-12-23_21-05-09.mp4")
        );
    }

    #[test]
    fn reserves_unique_paths_for_same_second_captures() {
        let ts = Local.with_ymd_and_hms(2026, 12, 23, 21, 5, 9).unwrap();
        let base = Path::new(r"C:\Users\Test\Videos\Flare_ReserveUnitTest");
        let r1 = reserve_capture_path(base, ts, "avif");
        let r2 = reserve_capture_path(base, ts, "avif");
        assert_ne!(r1.path(), r2.path());
        assert!(r2.path().to_string_lossy().ends_with("_1.avif"));
    }

    #[tokio::test]
    async fn changing_layout_keeps_previous_captures_and_concurrent_videos() {
        let root = PathBuf::from(format!("target/layout-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut cfg = Config {
            output_dir: root.clone(),
            ..Config::default()
        };
        let ts = Local.with_ymd_and_hms(2026, 12, 23, 21, 5, 9).unwrap();
        let game_dir = capture_directory(&cfg, "Game: One");
        assert_eq!(game_dir, root.join("Game_ One"));
        fs::create_dir(&game_dir).unwrap();
        let old = reserve_capture_path(&game_dir, ts, "avif");
        fs::write(old.path(), b"old").unwrap();

        cfg.organize_by_game = false;
        let restored: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        let dir = capture_directory(&restored, "Game: One");
        assert_eq!(dir, root);
        let new = reserve_capture_path(&dir, ts, "avif");
        assert_eq!(new.path(), root.join("2026-12-23_21-05-09.avif"));
        fs::write(new.path(), b"new").unwrap();
        let replay = root.join("replay.mp4");
        let recording = root.join("recording.mp4");
        fs::write(&replay, b"clip").unwrap();
        fs::write(&recording, b"recording").unwrap();
        let (a, b) = tokio::try_join!(
            organize_capture_async(replay, dir, ts),
            organize_capture_async(recording, capture_directory(&restored, "Another game"), ts),
        )
        .unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::read(&a).unwrap(), b"clip");
        assert_eq!(fs::read(&b).unwrap(), b"recording");
        assert_eq!(fs::read(old.path()).unwrap(), b"old");
        let entries = crate::ui::dashboard::captures::scan_captures(&root);
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.game_name == "Main folder")
                .count(),
            3
        );
        for path in [old.path(), new.path(), &a, &b] {
            fs::remove_file(path).unwrap();
        }
        fs::remove_dir(game_dir).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
