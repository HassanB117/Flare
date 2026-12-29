use std::mem::size_of;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId,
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

/// Common non-game apps that frequently run fullscreen (browsers, editors, media players, terminals)
/// and should not automatically wake On-Demand mode unless explicitly listed in `extra_game_exes`.
const NON_GAME_FULLSCREEN_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "arc.exe",
    "code.exe",
    "devenv.exe",
    "windowsterminal.exe",
    "powershell.exe",
    "pwsh.exe",
    "cmd.exe",
    "obs64.exe",
    "discord.exe",
    "spotify.exe",
    "vlc.exe",
    "mpv.exe",
    "photos.exe",
    "applicationframehost.exe",
    "mstsc.exe",
    "slack.exe",
    "teams.exe",
    "ms-teams.exe",
    "notion.exe",
    "obsidian.exe",
    "notepad.exe",
    "notepad++.exe",
];

/// Detects the active foreground game/application on demand (zero background polling).
pub fn detect_active_game() -> String {
    game_for_window(unsafe { GetForegroundWindow() }.0 as isize)
}

/// Use the same foreground window for the game folder and monitor selection.
pub(super) fn game_for_window(raw: isize) -> String {
    unsafe {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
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

/// Checks whether `hwnd_raw` is a fullscreen game (or matches `extra_game_exes`) for On-Demand wake.
/// Invoked strictly on Win32 `EVENT_SYSTEM_FOREGROUND` notifications (zero polling).
pub fn detect_fullscreen_game_for_hwnd(
    hwnd_raw: isize,
    extra_game_exes: &[String],
) -> Option<String> {
    if hwnd_raw == 0 {
        return None;
    }

    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let exe_name = get_window_exe_name(hwnd);

        if let Some(ref exe) = exe_name {
            if matches_extra_game_exe(exe, extra_game_exes) {
                return Some(resolve_window_display_name(hwnd, Some(exe)));
            }
            if is_excluded_non_game_exe(exe) {
                return None;
            }
        }

        // Even when kernel anti-cheat blocks OpenProcess (exe_name == None), still allow
        // fullscreen detection via D3D state or monitor-covering geometry + window title.
        let d3d_fullscreen = SHQueryUserNotificationState()
            .map(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN)
            .unwrap_or(false);

        if d3d_fullscreen || is_window_covering_monitor(hwnd) {
            let name = resolve_window_display_name(hwnd, exe_name.as_deref());
            if exe_name.is_some() || name != FALLBACK_GAME_NAME {
                return Some(name);
            }
        }

        None
    }
}

unsafe fn resolve_window_display_name(hwnd: HWND, exe_name: Option<&str>) -> String {
    let title = unsafe { get_window_title(hwnd) };
    if !title.is_empty() && !title.eq_ignore_ascii_case("Program Manager") {
        return sanitize_game_name(&title);
    }
    exe_name
        .and_then(|exe| Path::new(exe).file_stem().and_then(|s| s.to_str()))
        .map(sanitize_game_name)
        .unwrap_or_else(|| FALLBACK_GAME_NAME.to_string())
}

unsafe fn is_window_covering_monitor(hwnd: HWND) -> bool {
    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return false;
    }

    let hmonitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mon_info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmonitor, &mut mon_info) }.as_bool() {
        return false;
    }

    rect_covers_monitor(
        (win_rect.left, win_rect.top, win_rect.right, win_rect.bottom),
        (
            mon_info.rcMonitor.left,
            mon_info.rcMonitor.top,
            mon_info.rcMonitor.right,
            mon_info.rcMonitor.bottom,
        ),
    )
}

pub(crate) fn matches_extra_game_exe(exe_name: &str, extra_game_exes: &[String]) -> bool {
    extra_game_exes
        .iter()
        .any(|entry| entry.trim().eq_ignore_ascii_case(exe_name))
}

pub(crate) fn is_excluded_non_game_exe(exe_name: &str) -> bool {
    let lower = exe_name.to_ascii_lowercase();
    DESKTOP_SHELL_EXES.iter().any(|&s| s == lower)
        || NON_GAME_FULLSCREEN_EXES.iter().any(|&s| s == lower)
}

pub(crate) fn rect_covers_monitor(win: (i32, i32, i32, i32), mon: (i32, i32, i32, i32)) -> bool {
    let (wl, wt, wr, wb) = win;
    let (ml, mt, mr, mb) = mon;
    let mon_w = mr - ml;
    let mon_h = mb - mt;
    if mon_w <= 0 || mon_h <= 0 {
        return false;
    }
    // Allow 2px border tolerance for borderless-fullscreen game windows
    wl <= ml + 2 && wt <= mt + 2 && wr >= mr - 2 && wb >= mb - 2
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
    let truncated: String = collapsed.chars().take(64).collect();
    let trimmed = truncated.trim_matches(|c| c == '.' || c == ' ');

    if trimmed.is_empty() {
        FALLBACK_GAME_NAME.to_string()
    } else {
        trimmed.to_string()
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

    #[test]
    fn classifies_non_game_exes_and_allowlist() {
        assert!(is_excluded_non_game_exe("chrome.exe"));
        assert!(is_excluded_non_game_exe("Explorer.EXE"));
        assert!(!is_excluded_non_game_exe("Cyberpunk2077.exe"));

        let allow = vec!["my_windowed_game.exe".to_string()];
        assert!(matches_extra_game_exe("My_Windowed_Game.EXE", &allow));
        assert!(!matches_extra_game_exe("chrome.exe", &allow));
    }

    #[test]
    fn detects_borderless_fullscreen_rect_coverage() {
        assert!(rect_covers_monitor((0, 0, 2560, 1440), (0, 0, 2560, 1440)));
        assert!(rect_covers_monitor(
            (-1, -1, 2561, 1441),
            (0, 0, 2560, 1440)
        ));
        assert!(!rect_covers_monitor(
            (100, 100, 1920, 1080),
            (0, 0, 2560, 1440)
        ));
    }
}
