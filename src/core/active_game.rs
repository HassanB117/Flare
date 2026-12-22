use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
};
use windows::core::PWSTR;

/// Fallback folder name when no identifiable game/application window is active.
pub const FALLBACK_GAME_NAME: &str = "Desktop";

const DESKTOP_SHELL_EXES: &[&str] = &[
    "explorer.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "lockapp.exe",
    "taskmgr.exe",
    "flare.exe",
];

/// Detects the active foreground game/application on demand (zero background polling).
pub fn detect_active_game() -> String {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return FALLBACK_GAME_NAME.to_string();
        }

        let exe_name = get_window_exe_name(hwnd);
        if let Some(ref exe) = exe_name {
            let lower = exe.to_ascii_lowercase();
            if DESKTOP_SHELL_EXES.iter().any(|&s| s == lower) {
                return FALLBACK_GAME_NAME.to_string();
            }
        }

        let title = get_window_title(hwnd);
        if !title.is_empty() && !title.eq_ignore_ascii_case("Program Manager") {
            return sanitize_game_name(&title);
        }

        if let Some(exe) = exe_name
            && let Some(stem) = Path::new(&exe).file_stem().and_then(|s| s.to_str())
        {
            return sanitize_game_name(stem);
        }

        FALLBACK_GAME_NAME.to_string()
    }
}

unsafe fn get_window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
        .trim()
        .to_string()
}

unsafe fn get_window_exe_name(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
    };
    let _ = unsafe { CloseHandle(handle) };

    if ok.is_err() || size == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..size as usize]);
    Path::new(&full)
        .file_name()
        .and_then(|n| n.to_str())
        .map(ToString::to_string)
}

/// Sanitizes a window title or executable name into a safe Windows folder name.
pub fn sanitize_game_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => ' ',
            other => other,
        })
        .collect();

    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c| c == '.' || c == ' ');

    if trimmed.is_empty() {
        FALLBACK_GAME_NAME.to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_invalid_windows_filename_chars() {
        assert_eq!(
            sanitize_game_name("Cyberpunk 2077: Phantom Liberty?"),
            "Cyberpunk 2077_ Phantom Liberty_"
        );
        assert_eq!(sanitize_game_name("   ...  "), FALLBACK_GAME_NAME);
        assert_eq!(sanitize_game_name("Elden Ring"), "Elden Ring");
    }
}
