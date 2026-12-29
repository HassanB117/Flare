//! Recent captures scanner and Windows Explorer/Shell file actions for the Dashboard UI.

use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Local};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, w};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    Avif,
    Exr,
    Png,
    Video,
}

impl CaptureKind {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Avif => "AVIF",
            Self::Exr => "EXR",
            Self::Png => "PNG",
            Self::Video => "VIDEO",
        }
    }

    pub fn is_screenshot(self) -> bool {
        matches!(self, Self::Avif | Self::Exr | Self::Png)
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "avif" => Some(Self::Avif),
            "exr" => Some(Self::Exr),
            "png" | "jpg" | "jpeg" | "webp" => Some(Self::Png),
            "mp4" | "mkv" | "mov" | "webm" => Some(Self::Video),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub game_name: String,
    pub kind: CaptureKind,
    pub size_bytes: u64,
    pub modified: SystemTime,
    pub modified_label: String,
}

/// Scans `<output_dir>/<GameName>/*` (and root files) returning captures sorted newest-first.
pub fn scan_captures(output_dir: &Path) -> Vec<CaptureEntry> {
    let mut items = Vec::new();
    let Ok(root_entries) = fs::read_dir(output_dir) else {
        return items;
    };

    for entry in root_entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };

        if meta.is_dir() {
            let folder_name = entry.file_name().to_string_lossy().to_string();
            // Skip internal OBS staging folder
            if folder_name.starts_with('_') {
                continue;
            }
            if let Ok(sub_entries) = fs::read_dir(&path) {
                for sub in sub_entries.flatten() {
                    if let Some(item) = entry_from_path(sub.path(), &folder_name) {
                        items.push(item);
                    }
                }
            }
        } else if meta.is_file()
            && let Some(item) = entry_from_path(path, "Main folder")
        {
            items.push(item);
        }
    }

    items.sort_by_key(|a| std::cmp::Reverse(a.modified));
    items
}

fn entry_from_path(path: PathBuf, game_name: &str) -> Option<CaptureEntry> {
    let ext = path.extension()?.to_str()?;
    let kind = CaptureKind::from_extension(ext)?;
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }

    let file_name = path.file_name()?.to_string_lossy().to_string();
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let dt: DateTime<Local> = modified.into();
    let modified_label = dt.format("%Y-%m-%d %H:%M").to_string();

    Some(CaptureEntry {
        path,
        file_name,
        game_name: game_name.to_string(),
        kind,
        size_bytes: meta.len(),
        modified,
        modified_label,
    })
}

/// Formats a byte size cleanly (`158 KB`, `42.3 MB`, `1.24 GB`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Opens a file with its default Windows handler (Photos, Media Player, etc.) via `ShellExecuteW`
/// so there is no console flash and special characters (`&`, spaces, parentheses) work safely.
pub fn open_capture_file(path: &Path) {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Opens Windows Explorer with the exact file highlighted.
pub fn reveal_in_explorer(path: &Path) {
    let params = format!("/select,\"{}\"", path.display());
    let wide_params: Vec<u16> = params.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("explorer.exe"),
            PCWSTR(wide_params.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_human_readable_sizes() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(161_805), "158 KB");
        assert_eq!(format_bytes(44_354_764), "42.3 MB");
    }

    #[test]
    fn classifies_supported_capture_extensions() {
        assert_eq!(CaptureKind::from_extension("avif"), Some(CaptureKind::Avif));
        assert_eq!(CaptureKind::from_extension("MP4"), Some(CaptureKind::Video));
        assert_eq!(CaptureKind::from_extension("png"), Some(CaptureKind::Png));
        assert_eq!(CaptureKind::from_extension("EXR"), Some(CaptureKind::Exr));
        assert!(CaptureKind::Exr.is_screenshot());
        assert_eq!(CaptureKind::from_extension("txt"), None);
    }
}
