//! A short-lived, click-through save confirmation on the foreground monitor.
//! Thumbnail decoding runs off the UI thread and never writes a preview to disk.

use std::cell::RefCell;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Result, ensure};
use tokio::process::Command;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::backend::ffmpeg_path;
use crate::ui::dashboard::captures::format_bytes;

const WIDTH: i32 = 356;
const HEIGHT: i32 = 96;
const THUMB_W: i32 = 320;
const THUMB_H: i32 = 180;
const DISPLAY_MS: u32 = 3200;

#[derive(Clone, Copy)]
pub enum CaptureKind {
    Screenshot {
        hdr: bool,
        width: u32,
        height: u32,
        bytes: usize,
    },
    Replay,
    Recording,
}

#[derive(Debug, Clone)]
pub struct Preview {
    title: &'static str,
    game: String,
    details: String,
    pixels: Option<Vec<u8>>,
}

impl Preview {
    pub async fn new(kind: CaptureKind, game: &str, path: &Path) -> Self {
        let (title, details, hdr) = match kind {
            CaptureKind::Screenshot {
                hdr,
                width,
                height,
                bytes,
            } => {
                let mode = if hdr { " HDR" } else { "" };
                (
                    "Screenshot saved",
                    format!("{width}×{height}{mode}  ·  {}", format_bytes(bytes as u64)),
                    hdr,
                )
            }
            CaptureKind::Replay | CaptureKind::Recording => {
                let title = if matches!(kind, CaptureKind::Replay) {
                    "Replay saved"
                } else {
                    "Recording saved"
                };
                let format = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Video")
                    .to_uppercase();
                let details = tokio::fs::metadata(path)
                    .await
                    .map(|m| format!("{format}  ·  {}", format_bytes(m.len())))
                    .unwrap_or(format);
                (title, details, false)
            }
        };
        let pixels = tokio::time::timeout(Duration::from_secs(2), thumbnail(path, hdr))
            .await
            .ok()
            .flatten();
        Self {
            title,
            game: game.into(),
            details,
            pixels,
        }
    }
}

async fn thumbnail(path: &Path, hdr: bool) -> Option<Vec<u8>> {
    let exe = ffmpeg_path()?;
    let scale = format!(
        "scale={THUMB_W}:{THUMB_H}:force_original_aspect_ratio=decrease:force_divisible_by=2"
    );
    let pad = format!("pad={THUMB_W}:{THUMB_H}:(ow-iw)/2:(oh-ih)/2,format=bgra");
    let tone_map = "zscale=transfer=linear:npl=100,format=gbrpf32le,tonemap=tonemap=mobius:desat=1,zscale=primaries=bt709:transfer=iec61966-2-1:matrix=bt709:range=full,format=yuv444p";
    for tonemap in [true, false] {
        if tonemap && !hdr {
            continue;
        }
        let filter = if tonemap {
            format!("{scale},{tone_map},{pad}")
        } else {
            format!("{scale},{pad}")
        };
        let out = Command::new(&exe)
            .creation_flags(0x08000000 | 0x00004000)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .args(["-v", "error", "-nostdin", "-threads", "2", "-i"])
            .arg(path)
            .args([
                "-an",
                "-frames:v",
                "1",
                "-vf",
                &filter,
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .await
            .ok()?;
        if out.status.success() && out.stdout.len() == (THUMB_W * THUMB_H * 4) as usize {
            return Some(out.stdout);
        }
    }
    None
}

thread_local! {
    // The tray thread owns one popup. A burst replaces the preceding preview.
    static CURRENT: RefCell<Option<(HWND, Preview)>> = const { RefCell::new(None) };
    static QUIT_ON_DISMISSAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Give a recording finalized by Quit time to show its save confirmation.
pub fn quit_on_dismissal() -> bool {
    let visible = CURRENT.with_borrow(Option::is_some);
    QUIT_ON_DISMISSAL.set(visible);
    visible
}

fn scaled(n: i32, dpi: u32) -> i32 {
    (n * dpi as i32 + 48) / 96
}

pub fn show(preview: Preview) -> Result<()> {
    unsafe {
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let screen = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        GetMonitorInfoW(screen, &mut monitor).ok()?;
        let work = monitor.rcWork;
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = w!("FlareSavedPreview");
        let _ = RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class,
            PCWSTR::null(),
            WS_POPUP,
            work.left,
            work.top,
            WIDTH,
            HEIGHT,
            None,
            None,
            Some(instance),
            None,
        )?;
        if let Some((previous, _)) = CURRENT.replace(Some((hwnd, preview))) {
            let _ = DestroyWindow(previous);
        }
        if let Err(err) = position_popup(hwnd, work) {
            let _ = DestroyWindow(hwnd);
            return Err(err);
        }
    }
    Ok(())
}

fn position_popup(hwnd: HWND, work: RECT) -> Result<()> {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let px = |v| scaled(v, dpi);
        let (width, height, margin) = (px(WIDTH), px(HEIGHT), px(18));
        let corners = CreateRoundRectRgn(0, 0, width + 1, height + 1, px(24), px(24));
        // Windows owns the region after a successful SetWindowRgn.
        if SetWindowRgn(hwnd, Some(corners), false) == 0 {
            let _ = DeleteObject(corners.into());
        }
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        ensure!(
            SetTimer(Some(hwnd), 1, DISPLAY_MS, None) != 0,
            "Could not start popup timer"
        );
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            work.right - width - margin,
            work.bottom - height - margin,
            width,
            height,
            SWP_SHOWWINDOW | SWP_NOACTIVATE,
        )?;
    }
    Ok(())
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                CURRENT.with_borrow(|current| {
                    if let Some((window, preview)) = current
                        && *window == hwnd
                    {
                        draw(dc, GetDpiForWindow(hwnd), preview);
                    }
                });
                let _ = EndPaint(hwnd, &paint);
            }
            WM_TIMER => {
                let _ = KillTimer(Some(hwnd), 1);
                let _ = DestroyWindow(hwnd);
            }
            WM_DESTROY => CURRENT.with_borrow_mut(|current| {
                if current.as_ref().is_some_and(|(window, _)| *window == hwnd) {
                    *current = None;
                    if QUIT_ON_DISMISSAL.get() {
                        PostQuitMessage(0);
                    }
                }
            }),
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        LRESULT(0)
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(u32::from_le_bytes([r, g, b, 0]))
}

fn draw(dc: HDC, dpi: u32, preview: &Preview) {
    let px = |v| scaled(v, dpi);
    unsafe {
        let brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        let pen = SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, rgb(23, 28, 37));
        SetDCPenColor(dc, rgb(61, 70, 84));
        let _ = RoundRect(dc, 0, 0, px(WIDTH), px(HEIGHT), px(24), px(24));
        SelectObject(dc, brush);
        SelectObject(dc, pen);

        let left = if let Some(pixels) = &preview.pixels {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: THUMB_W,
                    biHeight: -THUMB_H,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let clip = CreateRoundRectRgn(px(12), px(12), px(140) + 1, px(84) + 1, px(12), px(12));
            SelectClipRgn(dc, Some(clip));
            SetStretchBltMode(dc, HALFTONE);
            let _ = SetBrushOrgEx(dc, 0, 0, None);
            StretchDIBits(
                dc,
                px(12),
                px(12),
                px(128),
                px(72),
                0,
                0,
                THUMB_W,
                THUMB_H,
                Some(pixels.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            SelectClipRgn(dc, None);
            let _ = DeleteObject(clip.into());
            154
        } else {
            18
        };

        SetBkMode(dc, TRANSPARENT);
        let label = |s: &str, top, size, weight, color| {
            let font = CreateFontW(
                -px(size),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            );
            let old = SelectObject(dc, font.into());
            SetTextColor(dc, color);
            let mut rect = RECT {
                left: px(left),
                top: px(top),
                right: px(WIDTH - 12),
                bottom: px(top + size + 7),
            };
            let mut text: Vec<u16> = s.encode_utf16().collect();
            DrawTextW(
                dc,
                &mut text,
                &mut rect,
                DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            SelectObject(dc, old);
            let _ = DeleteObject(font.into());
        };
        label(
            &format!("FLARE   ·   {}", preview.game),
            12,
            12,
            600,
            rgb(255, 153, 64),
        );
        label(preview.title, 33, 17, 600, rgb(245, 247, 250));
        label(&preview.details, 61, 13, 400, rgb(174, 187, 204));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn text_fallback_keeps_capture_details() {
        let popup = Preview::new(
            CaptureKind::Screenshot {
                hdr: true,
                width: 2560,
                height: 1440,
                bytes: 4 * 1024 * 1024,
            },
            "Desktop",
            Path::new("missing-thumbnail.avif"),
        )
        .await;
        assert!(popup.pixels.is_none());
        assert_eq!(popup.title, "Screenshot saved");
        assert_eq!(popup.details, "2560×1440 HDR  ·  4.0 MB");
    }
}
