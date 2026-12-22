use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Local};

use crate::core::active_game::sanitize_game_name;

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
/// Retries briefly if the capture engine is still closing its file handle, and falls back
/// to copy + remove when moving across different Windows volumes/drives.
pub async fn organize_capture_async(
    source_path: PathBuf,
    output_dir: PathBuf,
    game_name: String,
    timestamp: DateTime<Local>,
) -> Result<PathBuf> {
    let mut last_err = None;
    for attempt in 0..8 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        match organize_capture(&source_path, &output_dir, &game_name, timestamp) {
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

    if fs::rename(source_path, &dest).is_err() {
        fs::copy(source_path, &dest).with_context(|| {
            format!(
                "failed to copy capture from {} to {}",
                source_path.display(),
                dest.display()
            )
        })?;
        fs::remove_file(source_path).with_context(|| {
            format!(
                "failed to remove temporary capture {}",
                source_path.display()
            )
        })?;
    }

    Ok(dest)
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
}
