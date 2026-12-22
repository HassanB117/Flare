//! Subtle native Windows 11 toast notifications (`tauri-winrt-notification`)
//! and async Win32 sound cues (`PlaySoundW`).

use tauri_winrt_notification::{Duration, Toast};
use tracing::debug;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
use windows::core::PCWSTR;

use crate::config::NotificationConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueKind {
    Capture,
    Error,
}

pub fn notify_message(cfg: &NotificationConfig, title: &str, body: &str, cue: CueKind) {
    if cfg.sound {
        play_cue(cue);
    }
    if cfg.toast {
        let title = title.to_string();
        let body = body.to_string();
        std::thread::spawn(move || {
            let res = Toast::new(Toast::POWERSHELL_APP_ID)
                .title(&title)
                .text1(&body)
                .sound(None)
                .duration(Duration::Short)
                .show();
            if let Err(err) = res {
                debug!(error = %err, "Failed to display Windows toast notification");
            }
        });
    }
}

fn play_cue(cue: CueKind) {
    let alias = match cue {
        CueKind::Capture => "SystemAsterisk\0",
        CueKind::Error => "SystemHand\0",
    };
    let wide: Vec<u16> = alias.encode_utf16().collect();
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wide.as_ptr()),
            None,
            SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
        );
    }
}
