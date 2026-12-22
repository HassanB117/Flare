//! Native Win32 modal confirmation and alert dialogs (zero GUI framework overhead).

use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    MB_YESNO, MessageBoxW,
};
use windows::core::PCWSTR;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Shows a native Windows Yes/No confirmation dialog and returns `true` if the user clicked Yes.
pub fn confirm_yes_no(title: &str, body: &str) -> bool {
    let title_w = to_wide(title);
    let body_w = to_wide(body);
    unsafe {
        let res = MessageBoxW(
            None,
            PCWSTR(body_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND | MB_TOPMOST,
        );
        res == IDYES
    }
}

pub fn show_info(title: &str, body: &str) {
    let title_w = to_wide(title);
    let body_w = to_wide(body);
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(body_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
        );
    }
}

pub fn show_error(title: &str, body: &str) {
    let title_w = to_wide(title);
    let body_w = to_wide(body);
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(body_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}
