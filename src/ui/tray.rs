//! Native Win32 system tray icon and context menu (`tray-icon`).

use super::{
    native::{Canvas, rgb, scaled},
    theme::*,
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::{
            CreateSolidBrush, DeleteObject, MONITOR_DEFAULTTONEAREST, MonitorFromPoint,
        },
        UI::{
            Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED, ODT_MENU},
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::*,
        },
    },
    core::PWSTR,
};

use anyhow::{Context, Result};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::backend::BackendStatus;
use crate::config::{IdleMode, clamp_replay_buffer_seconds, format_replay_duration};
use crate::core::FlareAction;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    Idle,
    Ready,
    Recording,
}

pub struct TrayController {
    tray_icon: TrayIcon,
    icon_idle: Icon,
    icon_ready: Icon,
    icon_recording: Icon,
    current_state: TrayState,
    status: BackendStatus,
    replay_seconds: u32,
}

impl TrayController {
    pub fn new(replay_seconds: u32, idle_mode: IdleMode) -> Result<Self> {
        let icon = |pixels: &[u8]| {
            Icon::from_rgba(pixels.to_vec(), 64, 64).context("Could not load tray icon")
        };
        let icon_idle = icon(IDLE)?;
        let icon_ready = icon(FLAME)?;
        let icon_recording = icon(RECORDING)?;

        let initial_status = match idle_mode {
            IdleMode::AlwaysReady => "Flare — Connecting...",
            IdleMode::OnDemand => "Flare — Standby (On-Demand)",
        };

        let tray_icon = TrayIconBuilder::new()
            .with_tooltip(initial_status)
            .with_icon(icon_idle.clone())
            .build()
            .context("failed to create Windows system tray icon")?;

        let status = match idle_mode {
            IdleMode::AlwaysReady => BackendStatus::Connecting,
            IdleMode::OnDemand => BackendStatus::Standby,
        };
        update_menu(&status, replay_seconds);
        Ok(Self {
            status,
            tray_icon,
            icon_idle,
            icon_ready,
            icon_recording,
            current_state: TrayState::Idle,
            replay_seconds: clamp_replay_buffer_seconds(replay_seconds),
        })
    }

    pub fn update_status(&mut self, status: &BackendStatus) {
        self.status = status.clone();
        update_menu(status, self.replay_seconds);
        let (state, tooltip) = match status {
            BackendStatus::Standby => (
                TrayState::Idle,
                "Flare — Standby (Screenshots Ready)".to_string(),
            ),
            BackendStatus::Disconnected => (
                TrayState::Idle,
                "Flare — Disconnected (Screenshots Ready)".to_string(),
            ),
            BackendStatus::Connecting => {
                (TrayState::Idle, "Flare — Connecting to OBS...".to_string())
            }
            BackendStatus::Reconnecting {
                attempt,
                max_attempts,
            } => (
                TrayState::Idle,
                format!("Flare — Reconnecting to OBS ({attempt}/{max_attempts})..."),
            ),
            BackendStatus::Ready {
                recording_active: true,
                ..
            } => (TrayState::Recording, "Flare — Recording Active".to_string()),
            BackendStatus::Ready {
                replay_active: true,
                ..
            } => (TrayState::Ready, self.replay_tooltip()),
            BackendStatus::Ready { .. } => {
                (TrayState::Idle, "Flare — Ready (Replay Paused)".to_string())
            }
        };

        let _ = self.tray_icon.set_tooltip(Some(tooltip));
        if state != self.current_state {
            self.current_state = state;
            let icon = match state {
                TrayState::Idle => self.icon_idle.clone(),
                TrayState::Ready => self.icon_ready.clone(),
                TrayState::Recording => self.icon_recording.clone(),
            };
            let _ = self.tray_icon.set_icon(Some(icon));
        }
    }

    fn replay_tooltip(&self) -> String {
        let dur = format_replay_duration(self.replay_seconds);
        format!("Flare — {dur} Replay Buffer Ready")
    }

    pub fn update_replay_duration(&mut self, seconds: u32) {
        self.replay_seconds = clamp_replay_buffer_seconds(seconds);
        update_menu(&self.status, self.replay_seconds);
        if self.current_state == TrayState::Ready {
            let _ = self.tray_icon.set_tooltip(Some(self.replay_tooltip()));
        }
    }
}

// Keep Windows' native menu loop, dismissal, work-area placement and keyboard control.
// An owner-drawn row still carries a real label for accessibility.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    label: String,
    glyph: &'static str,
    action: FlareAction,
    enabled: bool,
}
impl Item {
    fn new(
        label: impl Into<String>,
        glyph: &'static str,
        action: FlareAction,
        enabled: bool,
    ) -> Self {
        Self {
            label: label.into(),
            glyph,
            action,
            enabled,
        }
    }
}

fn items(status: &BackendStatus, seconds: u32) -> Vec<Item> {
    use FlareAction::*;
    let ready = matches!(status, BackendStatus::Ready { .. });
    let asleep = matches!(status, BackendStatus::Standby | BackendStatus::Disconnected);
    let replay = matches!(
        status,
        BackendStatus::Ready {
            replay_active: true,
            ..
        }
    );
    let recording = matches!(
        status,
        BackendStatus::Ready {
            recording_active: true,
            ..
        }
    );
    vec![
        Item::new("Open Flare", "", OpenDashboard, true),
        Item::new("Take screenshot", "\u{e722}", TakeScreenshot, true),
        Item::new(
            format!("Save last {}", format_replay_duration(seconds)),
            "\u{e72c}",
            SaveReplay,
            replay,
        ),
        Item::new(
            if recording {
                "Stop recording"
            } else {
                "Start recording"
            },
            if recording { "\u{e71a}" } else { "\u{e7c8}" },
            ToggleRecording,
            ready || matches!(status, BackendStatus::Standby),
        ),
        Item::new(
            if replay {
                "Pause replay buffer"
            } else {
                "Resume replay buffer"
            },
            if replay { "\u{e769}" } else { "\u{e768}" },
            ToggleReplayBuffer,
            ready,
        ),
        Item::new(
            if asleep { "Wake engine" } else { "Standby" },
            "\u{e945}",
            ToggleEngineStandby,
            (ready || asleep) && !recording,
        ),
        Item::new("Quit Flare", "\u{e7e8}", Quit, true),
    ]
}

// The tray, owner-draw callbacks and backend UI messages share the Win32 thread.
thread_local! {
    static MENU:std::cell::RefCell<Vec<Item>>=const {std::cell::RefCell::new(Vec::new())};
}

pub(super) fn update_menu(status: &BackendStatus, seconds: u32) {
    MENU.replace(items(status, seconds));
}

fn row(id: u32) -> Option<Item> {
    MENU.with_borrow(|menu| menu.get(id.checked_sub(1)? as usize).cloned())
}

pub fn measure(item: &mut MEASUREITEMSTRUCT) -> bool {
    if item.CtlType != ODT_MENU || row(item.itemID).is_none() {
        return false;
    }
    let dpi = item.itemData as u32;
    item.itemWidth = scaled(230, dpi) as u32;
    let height = match item.itemID {
        1 => 54,
        7 => 49,
        _ => 38,
    };
    item.itemHeight = scaled(height, dpi) as u32;
    true
}

pub fn draw(item: &DRAWITEMSTRUCT) -> bool {
    if item.CtlType != ODT_MENU {
        return false;
    }
    let Some(Item {
        label: title,
        glyph,
        action,
        enabled,
    }) = row(item.itemID)
    else {
        return false;
    };
    let r = item.rcItem;
    let c = Canvas {
        dc: item.hDC,
        dpi: item.itemData as u32,
        bounds: r,
    };
    c.fill(r, BG_CARD);
    let first = action == FlareAction::OpenDashboard;
    let quit = action == FlareAction::Quit;
    if first || quit {
        let top = if first {
            r.bottom - c.px(4)
        } else {
            r.top + c.px(4)
        };
        c.fill(
            RECT {
                left: r.left + c.px(12),
                top,
                right: r.right - c.px(12),
                bottom: top + c.px(1),
            },
            BORDER_SUBTLE,
        );
    }
    let y = if quit {
        9
    } else if first {
        6
    } else {
        0
    };
    let muted = eframe::egui::Color32::from_gray(114);
    let active = enabled && item.itemState.0 & ODS_SELECTED.0 != 0;
    if active {
        let pad = c.px(5);
        c.surface(
            RECT {
                left: r.left + pad,
                top: r.top + c.px(y + 1),
                right: r.right - pad,
                bottom: r.top + c.px(y + 37),
            },
            7,
            BG_ELEVATED,
            BG_ELEVATED,
        );
    }
    if first {
        c.mark(13, 12, 25);
        c.label("Flare", (47, 12), 18, 600, TEXT_PRIMARY);
        c.label("Open", (158, 16), 13, 400, TEXT_SECONDARY);
        c.label("\u{e8a7}", (197, 18), 12, 400, TEXT_SECONDARY);
    } else {
        c.label(
            glyph,
            (18, y + 11),
            16,
            400,
            if !enabled {
                muted
            } else if action == FlareAction::ToggleRecording {
                ACCENT_RED
            } else if action == FlareAction::SaveReplay || active {
                ACCENT_FLARE
            } else {
                TEXT_SECONDARY
            },
        );
        c.label(
            &title,
            (47, y + 9),
            15,
            400,
            if enabled { TEXT_PRIMARY } else { muted },
        );
    }
    true
}

// WM_ENTERIDLE supplies the native menu window. Clip its one-pixel system
// outline so Windows cannot paint a light frame over the dark background.
pub fn trim_frame(window: HWND) {
    use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, GetWindowRgnBox, SetWindowRgn};
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(window, &mut rect).is_err() {
            return;
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let mut bounds = RECT::default();
        GetWindowRgnBox(window, &mut bounds);
        if width < 4
            || height < 4
            || bounds.left == 1
                && bounds.top == 1
                && bounds.right == width - 1
                && bounds.bottom == height - 1
        {
            return;
        }
        let diameter = scaled(16, windows::Win32::UI::HiDpi::GetDpiForWindow(window));
        let region = CreateRoundRectRgn(1, 1, width, height, diameter, diameter);
        if !region.0.is_null() && SetWindowRgn(window, Some(region), true) == 0 {
            let _ = DeleteObject(region.into());
        }
    }
}

pub fn popup(owner: HWND) -> Result<Option<FlareAction>> {
    unsafe {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt)?;
        let mut xdpi = 96;
        let mut ydpi = 96;
        let _ = GetDpiForMonitor(
            MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST),
            MDT_EFFECTIVE_DPI,
            &mut xdpi,
            &mut ydpi,
        );
        let menu = CreatePopupMenu()?;
        // Windows paints the margins outside the owner-drawn item rectangles.
        let background = CreateSolidBrush(rgb(BG_CARD));
        let result = (|| -> Result<_> {
            SetMenuInfo(
                menu,
                &MENUINFO {
                    cbSize: size_of::<MENUINFO>() as u32,
                    fMask: MIM_STYLE | MIM_BACKGROUND,
                    hbrBack: background,
                    dwStyle: MNS_NOCHECK,
                    ..Default::default()
                },
            )?;
            let snapshot = MENU.with_borrow(Clone::clone);
            for (i, entry) in snapshot.iter().enumerate() {
                let mut text: Vec<_> = entry.label.encode_utf16().chain([0]).collect();
                InsertMenuItemW(
                    menu,
                    i as u32,
                    true,
                    &MENUITEMINFOW {
                        cbSize: size_of::<MENUITEMINFOW>() as u32,
                        fMask: MIIM_ID | MIIM_FTYPE | MIIM_STRING | MIIM_DATA | MIIM_STATE,
                        fState: if entry.enabled {
                            MFS_ENABLED
                        } else {
                            MFS_DISABLED
                        },
                        fType: MFT_OWNERDRAW,
                        wID: i as u32 + 1,
                        dwItemData: xdpi as usize,
                        dwTypeData: PWSTR(text.as_mut_ptr()),
                        ..Default::default()
                    },
                )?;
            }
            let _ = SetForegroundWindow(owner);
            let id = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RIGHTALIGN,
                pt.x,
                pt.y,
                None,
                owner,
                None,
            )
            .0 as u32;
            let _ = PostMessageW(Some(owner), WM_NULL, Default::default(), Default::default());
            // A hotkey may have changed a toggle during the native menu loop.
            Ok(row(id)
                .filter(|now| now.enabled && snapshot.get(id as usize - 1) == Some(now))
                .map(|entry| entry.action))
        })();
        let _ = DestroyMenu(menu);
        let _ = DeleteObject(background.into());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "opens the native popup on an interactive Windows desktop"]
    fn native_menu_frame() {
        use windows::{
            Win32::{Foundation::LPARAM, Graphics::Gdi::*, System::Threading::GetCurrentThreadId},
            core::BOOL,
        };
        unsafe extern "system" fn capture(window: HWND, _: LPARAM) -> BOOL {
            unsafe {
                let mut class = [0; 32];
                let len = GetClassNameW(window, &mut class);
                if String::from_utf16_lossy(&class[..len as usize]) != "#32768"
                    || !IsWindowVisible(window).as_bool()
                {
                    return true.into();
                }
                let mut rect = RECT::default();
                if GetWindowRect(window, &mut rect).is_err() {
                    return true.into();
                }
                let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
                let src = GetWindowDC(Some(window));
                let dc = CreateCompatibleDC(Some(src));
                let bitmap = CreateCompatibleBitmap(src, w, h);
                let old = SelectObject(dc, bitmap.into());
                let _ = BitBlt(dc, 0, 0, w, h, Some(src), 0, 0, SRCCOPY);
                SelectObject(dc, old);
                let mut info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as _,
                        biWidth: w,
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 32,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bytes = vec![0u8; (w * h * 4) as usize];
                GetDIBits(
                    dc,
                    bitmap,
                    0,
                    h as _,
                    Some(bytes.as_mut_ptr().cast()),
                    &mut info,
                    DIB_RGB_COLORS,
                );
                for p in bytes.as_chunks_mut::<4>().0 {
                    p.swap(0, 2);
                    p[3] = 255;
                }
                let _ = image::save_buffer(
                    "target/tray-frame.png",
                    &bytes,
                    w as _,
                    h as _,
                    image::ColorType::Rgba8,
                );
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(dc);
                ReleaseDC(Some(window), src);
                false.into()
            }
        }
        unsafe extern "system" fn timer(_: HWND, _: u32, id: usize, _: u32) {
            unsafe {
                let _ = KillTimer(None, id);
                let _ = EnumThreadWindows(GetCurrentThreadId(), Some(capture), LPARAM(0));
                let _ = EndMenu();
            }
        }
        let owner = crate::HiddenEventWindow::create().unwrap();
        update_menu(
            &BackendStatus::Ready {
                replay_active: true,
                recording_active: false,
            },
            60,
        );
        unsafe {
            assert_ne!(SetTimer(None, 0, 600, Some(timer)), 0);
        }
        assert!(popup(owner.hwnd()).unwrap().is_none());
        let img = image::open("target/tray-frame.png").unwrap().into_rgb8();
        for i in 0..4 {
            for (x, y) in [
                (i, img.height() / 2),
                (img.width() - 1 - i, img.height() / 2),
                (img.width() / 2, i),
                (img.width() / 2, img.height() - 1 - i),
            ] {
                assert!(
                    img.get_pixel(x, y).0.iter().all(|v| *v < 100),
                    "bright menu border at {x}, {y}"
                );
            }
        }
    }
    #[test]
    fn tray_commands_and_cancellation() {
        update_menu(
            &BackendStatus::Ready {
                recording_active: false,
                replay_active: true,
            },
            90,
        );
        assert!(row(0).is_none());
        assert!(row(8).is_none());
        assert_eq!(row(3).unwrap().label, "Save last 1m 30s");
        for (i, action) in [
            FlareAction::OpenDashboard,
            FlareAction::TakeScreenshot,
            FlareAction::SaveReplay,
            FlareAction::ToggleRecording,
            FlareAction::ToggleReplayBuffer,
            FlareAction::ToggleEngineStandby,
            FlareAction::Quit,
        ]
        .into_iter()
        .enumerate()
        {
            let entry = row(i as u32 + 1).unwrap();
            assert_eq!(entry.action, action);
            assert!(entry.enabled);
        }
    }

    #[test]
    fn recording_and_standby_controls() {
        let recording = items(
            &BackendStatus::Ready {
                recording_active: true,
                replay_active: false,
            },
            30,
        );
        assert!(!recording[2].enabled);
        assert_eq!(recording[3].label, "Stop recording");
        assert_eq!(recording[4].label, "Resume replay buffer");
        assert!(!recording[5].enabled);
        let idle = items(&BackendStatus::Standby, 30);
        assert!(idle[1].enabled && idle[5].enabled);
        assert_eq!(idle[5].label, "Wake engine");
        assert!(!idle[2].enabled && !idle[4].enabled);
    }
}
