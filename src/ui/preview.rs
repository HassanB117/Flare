//! A short-lived, click-through save confirmation on the foreground monitor.
//! Thumbnail decoding runs off the UI thread and never writes a preview to disk.

use std::cell::RefCell;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use super::{
    native::{Canvas, scaled},
    theme::*,
};
use anyhow::{Result, ensure};
use tokio::process::Command;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::backend::native_still::capture::{
    CapturedFrame, CapturedPixels, PREVIEW_SIZE, preview_size,
};
use crate::backend::native_still::color::f16_to_f32;
use crate::backend::{ffmpeg_path, hdr_video};
use crate::ui::dashboard::captures::format_bytes;

const WIDTH: i32 = 382;
const HEIGHT: i32 = 96;
pub(super) const THUMB_W: i32 = PREVIEW_SIZE[0] as i32;
pub(super) const THUMB_H: i32 = PREVIEW_SIZE[1] as i32;
const DISPLAY_MS: u32 = 3200;

/// A fixed-size BGRA image sampled before encoding, on the GPU or CPU.
pub struct Thumbnail(Vec<u8>);

impl Thumbnail {
    pub fn take_from_frame(frame: &mut CapturedFrame) -> Option<Self> {
        let (w, h) = (frame.width as usize, frame.height as usize);
        let (tw, th) = (THUMB_W as usize, THUMB_H as usize);
        if let CapturedPixels::HdrPlanes(_, bgra) | CapturedPixels::SdrPlanes(_, bgra) =
            &mut frame.pixels
        {
            return (bgra.len() == tw * th * 4).then(|| Self(std::mem::take(bgra)));
        }
        let [width, height] = preview_size(frame.width, frame.height).map(|n| n as usize);
        let mut pixels = vec![0; tw * th * 4];
        // Use four evenly spaced samples per output pixel, independent of monitor size.
        for y in 0..height {
            let top = (4 * y + 1) * h / (4 * height) * w;
            let bottom = (4 * y + 3) * h / (4 * height) * w;
            for x in 0..width {
                let left = (4 * x + 1) * w / (4 * width);
                let right = (4 * x + 3) * w / (4 * width);
                let indices = [top + left, top + right, bottom + left, bottom + right];
                let dest = ((y + (th - height) / 2) * tw + x + (tw - width) / 2) * 4;
                for channel in 0..3 {
                    pixels[dest + channel] = match &frame.pixels {
                        CapturedPixels::HdrPlanes(..) | CapturedPixels::SdrPlanes(..) => {
                            unreachable!()
                        }
                        CapturedPixels::Bgr8Srgb(data) => {
                            let total: u32 = indices
                                .iter()
                                .map(|i| u32::from(data[i * 3 + channel]))
                                .sum();
                            ((total + 2) / 4) as u8
                        }
                        CapturedPixels::Rgb16Float(data) => {
                            let total: f32 = indices
                                .iter()
                                .map(|i| f16_to_f32(data[i * 3 + 2 - channel]))
                                .sum();
                            preview_channel(total * 0.25)
                        }
                    };
                }
                pixels[dest + 3] = 255;
            }
        }
        Some(Self(pixels))
    }
}

pub enum CaptureKind {
    Screenshot {
        hdr: bool,
        width: u32,
        height: u32,
        bytes: usize,
        preview: Option<Thumbnail>,
    },
    Replay,
    Recording,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupKind {
    Saved,
    Status,
    Error,
}

#[derive(Debug, Clone)]
pub struct Preview {
    title: String,
    kind: PopupKind,
    game: String,
    details: String,
    pixels: Option<Vec<u8>>,
}

impl Preview {
    pub fn message(title: &str, details: &str, error: bool) -> Self {
        Self {
            title: title.strip_prefix("Flare — ").unwrap_or(title).into(),
            details: details.into(),
            game: String::new(),
            kind: if error {
                PopupKind::Error
            } else {
                PopupKind::Status
            },
            pixels: None,
        }
    }

    fn height(&self) -> i32 {
        if self.kind == PopupKind::Saved {
            return HEIGHT;
        }
        // Allow wrapped text for status and error details.
        let lines: usize = self
            .details
            .lines()
            .map(|s| s.chars().count().div_ceil(43).max(1))
            .sum();
        60 + 20 * lines.clamp(1, 7) as i32
    }

    pub async fn new(kind: CaptureKind, game: &str, path: &Path) -> Self {
        let (title, details, preview) = match kind {
            CaptureKind::Screenshot {
                hdr,
                width,
                height,
                bytes,
                preview,
            } => {
                let mode = if hdr { " HDR" } else { "" };
                (
                    "Screenshot saved",
                    format!("{width}×{height}{mode}  ·  {}", format_bytes(bytes as u64)),
                    preview,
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
                (title, details, None)
            }
        };
        let pixels = match preview {
            Some(Thumbnail(pixels)) => Some(pixels),
            None => tokio::time::timeout(Duration::from_secs(2), thumbnail(path))
                .await
                .ok()
                .flatten(),
        };
        Self {
            title: title.into(),
            kind: PopupKind::Saved,
            game: game.into(),
            details,
            pixels,
        }
    }
}

// Shared by native screenshots, video popups and library tiles. scRGB 1.0 = 80 nits.
fn preview_channel(linear: f32) -> u8 {
    let v = linear.max(0.0);
    ((v / (1.0 + v)).powf(1.0 / 2.2) * 255.0).round() as u8
}

fn linear_preview(planar: &[u8]) -> Option<Vec<u8>> {
    let count = (THUMB_W * THUMB_H) as usize;
    if planar.len() != count * 12 {
        return None;
    }
    let mut bgra = vec![255; count * 4];
    // FFmpeg's gbrpf32le planes are G, B, R.
    for (plane, channel) in [1, 0, 2].into_iter().enumerate() {
        for (pixel, bytes) in planar[plane * count * 4..][..count * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
        {
            let linear = f32::from_le_bytes(*bytes);
            bgra[pixel * 4 + channel] = preview_channel(linear);
        }
    }
    Some(bgra)
}

pub(crate) async fn thumbnail(path: &Path) -> Option<Vec<u8>> {
    let exe = ffmpeg_path()?;
    let scale = format!(
        "scale={THUMB_W}:{THUMB_H}:force_original_aspect_ratio=decrease:force_divisible_by=2,pad={THUMB_W}:{THUMB_H}:(ow-iw)/2:(oh-ih)/2"
    );
    // Resize first. Only a single thumbnail-sized frame needs linearization.
    if hdr_video::is_pq(path).await {
        let filter =
            format!("{scale},zscale=primaries=bt709:transfer=linear:npl=80,format=gbrpf32le");
        if let Some(data) = decode_thumbnail(&exe, path, &filter).await
            && let Some(pixels) = linear_preview(&data)
        {
            return Some(pixels);
        }
    }
    // Also serves FFmpeg builds without zscale.
    let data = decode_thumbnail(&exe, path, &format!("{scale},format=bgra")).await?;
    (data.len() == (THUMB_W * THUMB_H * 4) as usize).then_some(data)
}

async fn decode_thumbnail(exe: &Path, path: &Path, filter: &str) -> Option<Vec<u8>> {
    let out = Command::new(exe)
        .creation_flags(0x08000000 | 0x00004000)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "-v",
            "error",
            "-nostdin",
            "-threads",
            "2",
            "-filter_threads",
            "1",
            "-i",
        ])
        .arg(path)
        .args([
            "-an",
            "-frames:v",
            "1",
            "-vf",
            filter,
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()
        .await
        .ok()?;
    out.status.success().then_some(out.stdout)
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

pub fn show(preview: Preview) -> Result<()> {
    let height = preview.height();
    let timeout = if preview.kind == PopupKind::Error {
        8500
    } else {
        DISPLAY_MS
    };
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
        if let Err(err) = position_popup(hwnd, work, height, timeout) {
            let _ = DestroyWindow(hwnd);
            return Err(err);
        }
    }
    Ok(())
}

fn position_popup(hwnd: HWND, work: RECT, height: i32, timeout: u32) -> Result<()> {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let px = |v| scaled(v, dpi);
        let (width, height, margin) = (px(WIDTH), px(height), px(18));
        let corners = CreateRoundRectRgn(0, 0, width + 1, height + 1, px(24), px(24));
        // Windows owns the region after a successful SetWindowRgn.
        if SetWindowRgn(hwnd, Some(corners), false) == 0 {
            let _ = DeleteObject(corners.into());
        }
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        ensure!(
            SetTimer(Some(hwnd), 1, timeout, None) != 0,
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

fn draw(dc: HDC, dpi: u32, preview: &Preview) {
    let px = |v| scaled(v, dpi);
    let canvas = Canvas {
        dc,
        dpi,
        bounds: RECT {
            left: 0,
            top: 0,
            right: px(WIDTH),
            bottom: px(preview.height()),
        },
    };
    canvas.surface(canvas.bounds, 12, BG_CARD, BORDER_SUBTLE);
    if preview.kind != PopupKind::Saved {
        let error = preview.kind == PopupKind::Error;
        canvas.mark(14, 14, 24);
        canvas.label("Flare", (46, 15), 16, 600, TEXT_PRIMARY);
        canvas.label(
            &preview.title,
            (100, 15),
            16,
            600,
            if error { ACCENT_RED } else { ACCENT_FLARE },
        );
        canvas.paragraph(&preview.details, (18, 46), TEXT_SECONDARY);
        return;
    }
    unsafe {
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

        canvas.mark(left, 12, 17);
        canvas.label(
            &format!("Flare   ·   {}", preview.game),
            (left + 22, 11),
            13,
            600,
            ACCENT_FLARE,
        );
        canvas.label(&preview.title, (left, 33), 17, 600, TEXT_PRIMARY);
        canvas.label(&preview.details, (left, 61), 13, 400, TEXT_SECONDARY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_shell_surfaces() {
        use crate::ui::tray;
        use windows::Win32::UI::Controls::{
            DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED, ODT_MENU,
        };
        let (width, height) = (382, 320);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut ptr = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut ptr, None, 0).unwrap();
            let prev = SelectObject(dc, bitmap.into());
            let render = |name: &str, w: usize, h: usize| {
                let _ = GdiFlush();
                let pixels = std::slice::from_raw_parts(
                    ptr.cast::<u8>(),
                    width as usize * height as usize * 4,
                );
                let rgb: Vec<u8> = pixels
                    .chunks_exact(width as usize * 4)
                    .take(h)
                    .flat_map(|line| {
                        line.as_chunks::<4>()
                            .0
                            .iter()
                            .take(w)
                            .flat_map(|p| [p[2], p[1], p[0]])
                    })
                    .collect();
                if std::env::var_os("FLARE_RENDER_TESTS").is_some() {
                    image::save_buffer(
                        format!("target/flare-{name}.png"),
                        &rgb,
                        w as u32,
                        h as u32,
                        image::ColorType::Rgb8,
                    )
                    .unwrap();
                }
                assert!(
                    rgb.as_chunks::<3>()
                        .0
                        .iter()
                        .any(|&[r, g, b]| r > 220 && g > 210 && b > 210)
                );
            };
            let mut y = 0;
            tray::update_menu(
                &crate::backend::BackendStatus::Ready {
                    replay_active: true,
                    recording_active: false,
                },
                30,
            );
            for id in 1..=7 {
                let mut item = MEASUREITEMSTRUCT {
                    CtlType: ODT_MENU,
                    itemID: id,
                    itemData: 96,
                    ..Default::default()
                };
                assert!(tray::measure(&mut item));
                let bottom = y + item.itemHeight as i32;
                assert!(tray::draw(&DRAWITEMSTRUCT {
                    CtlType: ODT_MENU,
                    itemID: id,
                    itemData: 96,
                    hDC: dc,
                    itemState: if id == 2 {
                        ODS_SELECTED
                    } else {
                        Default::default()
                    },
                    rcItem: RECT {
                        left: 0,
                        top: y,
                        right: 230,
                        bottom
                    },
                    ..Default::default()
                }));
                y = bottom;
            }
            render("menu", 230, y as usize);
            let msg = Preview::message(
                "Flare — Recording started",
                "Capturing Cyberpunk 2077",
                false,
            );
            draw(dc, 96, &msg);
            render("notice", WIDTH as usize, msg.height() as usize);
            let saved = Preview {
                title: "Replay saved".into(),
                details: "MP4  ·  72 MB".into(),
                game: "Desktop".into(),
                kind: PopupKind::Saved,
                pixels: None,
            };
            draw(dc, 96, &saved);
            render("saved", WIDTH as usize, HEIGHT as usize);
            SelectObject(dc, prev);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
        }
    }

    #[test]
    fn pq_thumbnail_matches_native_scrgb_tone_curve() {
        let count = (THUMB_W * THUMB_H) as usize;
        let mut data = vec![0u8; count * 12];
        data[..4].copy_from_slice(&1.0f32.to_le_bytes());
        data[4 * count..4 * count + 4].copy_from_slice(&(-0.2f32).to_le_bytes());
        data[8 * count..8 * count + 4].copy_from_slice(&12.5f32.to_le_bytes());
        assert_eq!(&linear_preview(&data).unwrap()[..4], &[0, 186, 246, 255]);
        assert!(linear_preview(&data[4..]).is_none());
    }

    #[test]
    fn native_preview_preserves_channel_order_and_aspect_ratio() {
        let center = ((THUMB_H / 2 * THUMB_W + THUMB_W / 2) * 4) as usize;
        let sdr = Thumbnail::take_from_frame(&mut CapturedFrame {
            width: 1,
            height: 1,
            pixels: CapturedPixels::Bgr8Srgb(vec![10, 30, 50]),
        })
        .unwrap();
        assert_eq!(&sdr.0[center..center + 4], &[10, 30, 50, 255]);
        assert_eq!(&sdr.0[..3], &[0; 3]);
        let hdr = Thumbnail::take_from_frame(&mut CapturedFrame {
            width: 1,
            height: 1,
            pixels: CapturedPixels::Rgb16Float(vec![0x3c00, 0, 0]),
        })
        .unwrap();
        assert_eq!(&hdr.0[center..center + 2], &[0, 0]);
        assert!(hdr.0[center + 2] > 0);
    }

    #[tokio::test]
    #[ignore = "manual benchmark for 1440p HDR conversion, save and thumbnail with FFmpeg"]
    async fn hdr_save_latency() {
        use crate::backend::native_still::{PreparedNativeCapture, encode_and_save};
        use std::time::Instant;

        let (width, height) = (2560, 1440);
        let mut samples = Vec::with_capacity((width * height * 3) as usize);
        let mut seed = 42u32;
        for y in 0..height {
            for x in 0..width {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let [r, g, b, _] = seed.to_le_bytes();
                let base = 0x3000 + ((x + y) % 4096) as u16;
                samples.extend_from_slice(&[base + r as u16, base + g as u16, base + b as u16]);
            }
        }
        let mut capture = PreparedNativeCapture {
            monitor_name: "Synthetic HDR".into(),
            frame: CapturedFrame {
                width,
                height,
                pixels: CapturedPixels::Rgb16Float(samples),
            },
            capture_ms: 0,
        };
        let out = Path::new("target/latency-hdr.avif");
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let start = Instant::now();
        let preview = Thumbnail::take_from_frame(&mut capture.frame).unwrap();
        let saved = encode_and_save(capture, out, &Default::default()).unwrap();
        let popup = Preview::new(
            CaptureKind::Screenshot {
                hdr: true,
                width,
                height,
                bytes: saved.bytes_written,
                preview: Some(preview),
            },
            "Benchmark",
            out,
        )
        .await;
        let elapsed = start.elapsed();
        assert!(saved.bytes_written < 8_000_000);
        assert_eq!(
            popup.pixels.unwrap().len(),
            (THUMB_W * THUMB_H * 4) as usize
        );
        println!("1440p HDR save including thumbnail {elapsed:?}");
        std::fs::remove_file(out).unwrap();
    }

    #[tokio::test]
    async fn text_fallback_keeps_capture_details() {
        let popup = Preview::new(
            CaptureKind::Screenshot {
                hdr: true,
                width: 2560,
                height: 1440,
                bytes: 4 * 1024 * 1024,
                preview: None,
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
