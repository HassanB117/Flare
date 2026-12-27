//! Phase 2: Native True-HDR Screenshots (10-bit HDR AVIF + SDR AVIF).
//!
//! Pipeline (0% idle overhead, invoked strictly on hotkey press):
//! 1. Query target monitor HDR/SDR advanced color state via Win32 DisplayConfig.
//! 2. Grab a single `R16G16B16A16_FLOAT` scRGB (HDR) or `B8G8R8A8_UNORM` (SDR) frame
//!    via Windows Graphics Capture (`CreateFreeThreaded`).
//! 3. Convert scRGB -> 10-bit BT.2020 PQ ST.2084 (or clean sRGB -> BT.709 for SDR).
//! 4. Encode to AVIF via pure-Rust `rav1e` + `avif-serialize` with explicit CICP `colr` (`nclx`) metadata.

pub mod capture;
pub mod color;
pub mod display;
pub mod encode;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use tracing::{info, warn};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use crate::backend::native_still::capture::{CapturedFrame, CapturedPixels, capture_monitor_frame};
use crate::backend::native_still::color::{
    convert_bgra8_srgb_to_bt709_8bit, convert_scrgb16f_to_bt2020_pq_10bit,
};
use crate::backend::native_still::display::query_target_monitor;
use crate::backend::native_still::encode::{encode_hdr_bt2020_pq_avif, encode_sdr_srgb_avif};
use crate::config::ScreenshotConfig;

#[derive(Debug, Clone)]
pub struct NativeStillResult {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub is_hdr: bool,
    pub bytes_written: usize,
}

/// Captured monitor pixels held in RAM awaiting background AVIF encoding.
pub struct PreparedNativeCapture {
    pub monitor_name: String,
    pub frame: CapturedFrame,
    pub capture_ms: u128,
}

/// Captures the current foreground window handle as an `isize` so it can be sent to a worker thread.
pub fn current_foreground_hwnd() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// Stage 1 (~15–40 ms): queries the monitor's HDR state and grabs a single WGC frame to CPU RAM,
/// then immediately releases all D3D11 and WGC resources (0% idle overhead).
pub fn capture_native_frame(
    foreground_hwnd: isize,
    capture_cursor: bool,
) -> Result<PreparedNativeCapture> {
    let t0 = Instant::now();
    let monitor = query_target_monitor(foreground_hwnd);

    let frame = match capture_monitor_frame(monitor.hmonitor, monitor.hdr_enabled, capture_cursor) {
        Ok(frame) => frame,
        Err(hdr_err) if monitor.hdr_enabled => {
            warn!(
                monitor = %monitor.device_name,
                error = %hdr_err,
                "WGC HDR FP16 capture failed; retrying in SDR BGRA8 mode"
            );
            capture_monitor_frame(monitor.hmonitor, false, capture_cursor).with_context(|| {
                format!(
                    "WGC frame capture failed on monitor '{}' (hdr_err={hdr_err:#})",
                    monitor.device_name
                )
            })?
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "WGC frame capture failed on monitor '{}' (hdr={}, bpc={}, flags={:#x})",
                    monitor.device_name,
                    monitor.hdr_enabled,
                    monitor.bits_per_channel,
                    monitor.raw_color_flags
                )
            });
        }
    };

    Ok(PreparedNativeCapture {
        monitor_name: monitor.device_name,
        frame,
        capture_ms: t0.elapsed().as_millis(),
    })
}

/// Stage 2 (background worker): converts the captured frame and encodes a 10-bit HDR PQ or
/// 8-bit SDR AVIF file to `target_path`.
pub fn encode_and_save_avif(
    captured: PreparedNativeCapture,
    target_path: &Path,
    config: &ScreenshotConfig,
) -> Result<NativeStillResult> {
    let t_encode = Instant::now();
    let width = captured.frame.width;
    let height = captured.frame.height;

    let (avif_bytes, is_hdr) = match &captured.frame.pixels {
        CapturedPixels::Rgba16Float(rgba16f) => {
            let yuv = convert_scrgb16f_to_bt2020_pq_10bit(
                rgba16f,
                width as usize,
                height as usize,
                config.chroma_subsampling,
            );
            let bytes = encode_hdr_bt2020_pq_avif(&yuv, config)?;
            (bytes, true)
        }
        CapturedPixels::Bgra8Srgb(bgra8) => {
            let yuv = convert_bgra8_srgb_to_bt709_8bit(
                bgra8,
                width as usize,
                height as usize,
                config.chroma_subsampling,
            );
            let bytes = encode_sdr_srgb_avif(&yuv, config)?;
            (bytes, false)
        }
    };

    let encode_ms = t_encode.elapsed().as_millis();

    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!("failed to create screenshot directory {}", parent.display())
        })?;
    }

    // Write atomically via a temporary sibling file so Explorer/Photos/Dashboard never see
    // half-written AVIF bytes.
    let tmp_path = target_path.with_extension("avif.tmp");
    fs::write(&tmp_path, &avif_bytes).with_context(|| {
        format!(
            "failed to write temporary AVIF screenshot to {}",
            tmp_path.display()
        )
    })?;
    if let Err(rename_err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        fs::write(target_path, &avif_bytes).with_context(|| {
            format!(
                "failed to finalize AVIF screenshot to {} (rename error: {rename_err})",
                target_path.display()
            )
        })?;
    }

    let bytes_written = avif_bytes.len();
    info!(
        path = %target_path.display(),
        monitor = %captured.monitor_name,
        width,
        height,
        is_hdr,
        bytes_written,
        capture_ms = captured.capture_ms,
        encode_ms,
        "Saved native AVIF screenshot"
    );

    Ok(NativeStillResult {
        path: target_path.to_path_buf(),
        width,
        height,
        is_hdr,
        bytes_written,
    })
}

/// Convenience helper performing both Stage 1 (WGC capture) and Stage 2 (AVIF encode + save).
#[allow(dead_code)]
pub fn capture_and_save_avif(
    foreground_hwnd: isize,
    target_path: &Path,
    config: &ScreenshotConfig,
) -> Result<NativeStillResult> {
    let captured = capture_native_frame(foreground_hwnd, config.capture_cursor)?;
    encode_and_save_avif(captured, target_path, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "captures the live Windows monitor; run manually with --ignored --nocapture"]
    fn live_capture_monitor_avif() {
        let out_path = std::env::var_os("FLARE_LIVE_TEST_OUT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target/live_test.avif"));

        let fg = current_foreground_hwnd();
        let monitor = query_target_monitor(fg);
        println!(
            "Target monitor: '{}' | HDR enabled: {} | Bits/channel: {} | raw flags: {:#x}",
            monitor.device_name,
            monitor.hdr_enabled,
            monitor.bits_per_channel,
            monitor.raw_color_flags
        );

        let cfg = ScreenshotConfig::default();
        let t0 = Instant::now();
        let captured =
            capture_native_frame(fg, cfg.capture_cursor).expect("live WGC monitor capture failed");
        let capture_ms = captured.capture_ms;

        let t_enc = Instant::now();
        let res =
            encode_and_save_avif(captured, &out_path, &cfg).expect("live AVIF encode/save failed");
        let encode_ms = t_enc.elapsed().as_millis();
        let total_ms = t0.elapsed().as_millis();

        println!(
            "Saved: {} | {}x{} | mode: {} | size: {} KB ({} bytes) | capture: {} ms | encode: {} ms | total: {} ms",
            res.path.display(),
            res.width,
            res.height,
            if res.is_hdr {
                "10-bit HDR PQ"
            } else {
                "8-bit SDR"
            },
            res.bytes_written / 1024,
            res.bytes_written,
            capture_ms,
            encode_ms,
            total_ms,
        );
        assert!(res.width > 0 && res.height > 0);
        assert!(res.bytes_written > 100);
    }
}
