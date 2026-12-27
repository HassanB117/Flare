use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Local};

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

/// Reserves a unique destination path `<output_dir>/<GameName>/<YYYY-MM-DD_HH-MM-SS>.<ext>`
/// across both existing files on disk and in-flight asynchronous encodes.
pub fn reserve_capture_path(
    output_dir: &Path,
    game_name: &str,
    timestamp: DateTime<Local>,
    extension: &str,
) -> ReservedCapturePath {
    let safe_game = sanitize_game_name(game_name);
    let ext = extension.trim_start_matches('.');
    let stem = timestamp.format("%Y-%m-%d_%H-%M-%S");
    let dir = output_dir.join(safe_game);

    let mut guard = reserved_set().lock().unwrap_or_else(|e| e.into_inner());
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() && !guard.contains(&first) {
        guard.insert(first.clone());
        return ReservedCapturePath { path: first };
    }

    for suffix in 1u32..=999 {
        let next = dir.join(format!("{stem}_{suffix}.{ext}"));
        if !next.exists() && !guard.contains(&next) {
            guard.insert(next.clone());
            return ReservedCapturePath { path: next };
        }
    }

    let fallback = dir.join(format!(
        "{stem}_{}.{ext}",
        timestamp.timestamp_subsec_millis()
    ));
    guard.insert(fallback.clone());
    ReservedCapturePath { path: fallback }
}

/// Builds the organized destination path: `<output_dir>/<GameName>/<YYYY-MM-DD_HH-MM-SS>.<ext>`.
pub fn build_capture_path(
    output_dir: &Path,
    game_name: &str,
    timestamp: DateTime<Local>,
    extension: &str,
) -> PathBuf {
    let safe_game = sanitize_game_name(game_name);
    let ext = extension.trim_start_matches('.');
    let stem = timestamp.format("%Y-%m-%d_%H-%M-%S");
    let dir = output_dir.join(safe_game);

    let candidate = dir.join(format!("{stem}.{ext}"));
    if !candidate.exists() {
        return candidate;
    }

    for suffix in 1u32..=999 {
        let next = dir.join(format!("{stem}_{suffix}.{ext}"));
        if !next.exists() {
            return next;
        }
    }

    dir.join(format!(
        "{stem}_{}.{ext}",
        timestamp.timestamp_subsec_millis()
    ))
}

/// Moves a saved capture file into `<output_dir>/<GameName>/<YYYY-MM-DD_HH-MM-SS>.<ext>`.
/// Runs blocking filesystem I/O off the Tokio worker pool, retries with backoff when OBS or
/// Windows Defender still holds a file lock, and only falls back to copy+remove across drives.
pub async fn organize_capture_async(
    source_path: PathBuf,
    output_dir: PathBuf,
    game_name: String,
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
        let game = game_name.clone();
        let res =
            tokio::task::spawn_blocking(move || organize_capture(&src, &out, &game, timestamp))
                .await
                .context("organizer worker task panicked")?;
        match res {
            Ok(dest) => return Ok(dest),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to organize capture")))
}

/// Synchronous move/rename helper into `<output_dir>/<GameName>/<YYYY-MM-DD_HH-MM-SS>.<ext>`.
pub fn organize_capture(
    source_path: &Path,
    output_dir: &Path,
    game_name: &str,
    timestamp: DateTime<Local>,
) -> Result<PathBuf> {
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4");
    let dest = build_capture_path(output_dir, game_name, timestamp, ext);

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create capture directory {}", parent.display()))?;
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
        let path = build_capture_path(
            Path::new(r"C:\Users\Test\Videos\Flare"),
            "Hades II",
            ts,
            "mp4",
        );
        assert_eq!(
            path,
            PathBuf::from(r"C:\Users\Test\Videos\Flare\Hades II\2026-12-23_21-05-09.mp4")
        );
    }

    #[test]
    fn reserves_unique_paths_for_same_second_captures() {
        let ts = Local.with_ymd_and_hms(2026, 12, 23, 21, 5, 9).unwrap();
        let base = Path::new(r"C:\Users\Test\Videos\Flare_ReserveUnitTest");
        let r1 = reserve_capture_path(base, "Hades II", ts, "avif");
        let r2 = reserve_capture_path(base, "Hades II", ts, "avif");
        assert_ne!(r1.path(), r2.path());
        assert!(r2.path().to_string_lossy().ends_with("_1.avif"));
    }
}
