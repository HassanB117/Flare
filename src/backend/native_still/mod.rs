//! Native screenshots with lossless RGB or size-limited AVIF.
//!
//! On-demand pipeline (no continuous capture):
//! 1. Query target monitor HDR/SDR advanced color state via Win32 DisplayConfig.
//! 2. Grab a single `R16G16B16A16_FLOAT` scRGB (HDR) or `B8G8R8A8_UNORM` (SDR) frame
//!    via Windows Graphics Capture (`CreateFreeThreaded`).
//! 3. For True Lossless, save PNG (SDR) or OpenEXR (HDR) directly. Otherwise convert scRGB -> 10-bit BT.2020 PQ ST.2084 (or clean sRGB -> BT.709 for SDR).
//! 4. Encode to AVIF via libaom or rav1e with explicit CICP `colr` (`nclx`) metadata.

pub mod capture;
pub mod color;
pub mod display;
pub mod encode;
mod libaom;
mod lossless;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use tracing::{info, warn};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use crate::backend::native_still::capture::{CapturedFrame, CapturedPixels, capture_monitor_frame};
use crate::backend::native_still::color::{
    convert_bgr8_srgb_to_bt709_8bit, convert_scrgb16f_to_bt2020_pq_10bit,
};
use crate::backend::native_still::display::query_target_monitor;
use crate::backend::native_still::encode::{encode_hdr, encode_sdr};
use crate::config::ScreenshotConfig;

// Leave headroom for the game and OBS, including on codec retries.
fn screenshot_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .div_ceil(2)
        .min(8)
}

#[derive(Debug, Clone)]
pub struct NativeStillResult {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub is_hdr: bool,
    pub bytes_written: usize,
}

/// Captured monitor pixels held in RAM awaiting background encoding.
pub struct PreparedNativeCapture {
    pub monitor_name: String,
    pub frame: CapturedFrame,
    pub capture_ms: u128,
}

impl PreparedNativeCapture {
    pub fn extension(&self, config: &ScreenshotConfig) -> Result<&'static str> {
        if config.true_lossless {
            lossless::extension(&self.frame)
        } else {
            Ok("avif")
        }
    }
}

/// Captures the current foreground window handle as an `isize` so it can be sent to a worker thread.
pub fn current_foreground_hwnd() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

fn capture_options(config: &ScreenshotConfig, preview: bool) -> capture::Options {
    capture::Options {
        cursor: config.capture_cursor,
        gpu: (config.gpu_color_conversion && !config.true_lossless)
            .then_some(config.chroma_subsampling),
        preview,
    }
}

/// Stage 1: queries the monitor HDR state and grabs a single WGC frame to CPU RAM,
/// then closes WGC and releases staging memory. Only the device stays warm briefly.
pub fn capture_native_frame(
    foreground_hwnd: isize,
    config: &ScreenshotConfig,
    preview: bool,
) -> Result<PreparedNativeCapture> {
    let t0 = Instant::now();
    let monitor = query_target_monitor(foreground_hwnd);

    anyhow::ensure!(
        !config.true_lossless || monitor.color_state_known,
        "True Lossless could not determine whether the display is HDR or SDR"
    );
    let options = capture_options(config, preview);
    let frame = match capture_monitor_frame(monitor.hmonitor, monitor.hdr_enabled, options) {
        Ok(frame) => frame,
        Err(hdr_err) if monitor.hdr_enabled && !config.true_lossless => {
            warn!(
                monitor = %monitor.device_name,
                error = %hdr_err,
                "WGC HDR FP16 capture failed; retrying in SDR BGRA8 mode"
            );
            capture_monitor_frame(monitor.hmonitor, false, options).with_context(|| {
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

/// Always keep the original backend PNG in True Lossless mode or if it fits. Otherwise use the same size-limited SDR
/// encoder as native captures. Only the final, checked image gets a visible extension.
pub fn finalize_backend_png(
    staged: &Path,
    png_path: &Path,
    avif_path: &Path,
    config: &ScreenshotConfig,
) -> Result<NativeStillResult> {
    let start = Instant::now();
    let size = fs::metadata(staged)?.len();
    let reader = image::ImageReader::with_format(
        std::io::BufReader::new(fs::File::open(staged)?),
        image::ImageFormat::Png,
    );
    if config.true_lossless || size < config.size_limit_bytes() as u64 {
        let (width, height) = reader.into_dimensions()?;
        fs::rename(staged, png_path)?;
        return Ok(NativeStillResult {
            path: png_path.to_path_buf(),
            width,
            height,
            is_hdr: false,
            bytes_written: size as usize,
        });
    }

    let mut rgb = reader.decode()?.into_rgb8();
    let (width, height) = rgb.dimensions();
    for pixel in rgb.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    let captured = PreparedNativeCapture {
        monitor_name: "OBS".into(),
        frame: CapturedFrame {
            width,
            height,
            pixels: CapturedPixels::Bgr8Srgb(rgb.into_raw()),
        },
        capture_ms: start.elapsed().as_millis(),
    };
    encode_and_save(captured, avif_path, config)
}

enum Planes {
    Hdr(color::YuvPlanar10),
    Sdr(color::YuvPlanar8),
}

fn prepare_planes(frame: CapturedFrame, config: &ScreenshotConfig) -> Planes {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let sub = config.chroma_subsampling;
    match frame.pixels {
        CapturedPixels::HdrPlanes(yuv, _) => Planes::Hdr(yuv),
        CapturedPixels::SdrPlanes(yuv, _) => Planes::Sdr(yuv),
        CapturedPixels::Rgb16Float(rgb) => {
            Planes::Hdr(convert_scrgb16f_to_bt2020_pq_10bit(&rgb, w, h, sub))
        }
        CapturedPixels::Bgr8Srgb(bgr) => {
            Planes::Sdr(convert_bgr8_srgb_to_bt709_8bit(&bgr, w, h, sub))
        }
    }
}

/// Save original RGB before any conversion or quality selection in lossless mode.
pub fn encode_and_save(
    captured: PreparedNativeCapture,
    target_path: &Path,
    config: &ScreenshotConfig,
) -> Result<NativeStillResult> {
    if config.true_lossless {
        return lossless::save(captured.frame, target_path);
    }
    let t_encode = Instant::now();
    let width = captured.frame.width;
    let height = captured.frame.height;

    // GPU work is already included in capture_ms. The CPU path releases
    // the packed frame before encoding, even when the codec retries.
    let gpu_conversion = matches!(
        &captured.frame.pixels,
        CapturedPixels::HdrPlanes(..) | CapturedPixels::SdrPlanes(..)
    );
    let planes = prepare_planes(captured.frame, config);
    let convert_ms = t_encode.elapsed().as_millis();
    let (encoded, is_hdr) = match planes {
        Planes::Hdr(yuv) => (encode_hdr(yuv, config)?, true),
        Planes::Sdr(yuv) => (encode_sdr(yuv, config)?, false),
    };

    let avif_bytes = encoded.bytes;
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
    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to finalize AVIF screenshot to {}",
                target_path.display()
            )
        });
    }

    let bytes_written = avif_bytes.len();
    info!(
        path = %target_path.display(),
        monitor = %captured.monitor_name,
        width,
        height,
        is_hdr,
        bytes_written,
        quality = encoded.quality,
        encoder = encoded.encoder,
        attempts = encoded.attempts,
        limit_bytes = config.size_limit_bytes(),
        gpu_conversion,
        capture_ms = captured.capture_ms,
        convert_ms,
        codec_ms = encode_ms - convert_ms,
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

/// Convenience helper performing both Stage 1 (WGC capture) and Stage 2 (encode + save).
#[allow(dead_code)]
pub fn capture_and_save(
    foreground_hwnd: isize,
    target_path: &Path,
    config: &ScreenshotConfig,
) -> Result<NativeStillResult> {
    let captured = capture_native_frame(foreground_hwnd, config, false)?;
    encode_and_save(captured, target_path, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noisy_frame(width: u32, height: u32) -> image::RgbaImage {
        let mut seed = 42u32;
        image::RgbaImage::from_fn(width, height, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgba([r, g, b, 255])
        })
    }

    #[test]
    fn lossless_bypasses_gpu_conversion_and_size_limit_for_native_and_obs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = ScreenshotConfig {
            true_lossless: true,
            gpu_color_conversion: true,
            max_size_mb: 1,
            quality: 1,
            chroma_subsampling: crate::config::ChromaSubsampling::Cs420,
            ..Default::default()
        };
        assert!(capture_options(&cfg, true).gpu.is_none());
        let mut rgb = image::DynamicImage::ImageRgba8(noisy_frame(801, 601)).into_rgb8();
        let original = rgb.clone();
        for pixel in rgb.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        let captured = PreparedNativeCapture {
            monitor_name: "Synthetic".into(),
            capture_ms: 0,
            frame: CapturedFrame {
                width: rgb.width(),
                height: rgb.height(),
                pixels: CapturedPixels::Bgr8Srgb(rgb.into_raw()),
            },
        };
        assert_eq!(captured.extension(&cfg)?, "png");
        assert_eq!(captured.extension(&ScreenshotConfig::default())?, "avif");
        let native = dir.path().join("native.png");
        let saved = encode_and_save(captured, &native, &cfg)?;
        assert!(saved.bytes_written > cfg.size_limit_bytes());
        assert!(image::open(&native)?.into_rgb8() == original);

        let staged = dir.path().join("obs.png.tmp");
        let png = dir.path().join("obs.png");
        let avif = dir.path().join("obs.avif");
        fs::copy(&native, &staged)?;
        let saved = finalize_backend_png(&staged, &png, &avif, &cfg)?;
        assert_eq!(saved.path, png);
        assert!(fs::read(&native)? == fs::read(&png)?);
        assert!(!avif.exists());
        Ok(())
    }

    #[test]
    fn backend_keeps_small_png_and_reencodes_large_png_at_full_resolution() {
        let dir = PathBuf::from(format!("target/png-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let staged = dir.join("test.png.tmp");
        let png = dir.join("test.png");
        let avif = dir.join("test.avif");
        let cfg = ScreenshotConfig {
            max_size_mb: 1,
            speed: 10,
            ..Default::default()
        };
        noisy_frame(32, 32)
            .save_with_format(&staged, image::ImageFormat::Png)
            .unwrap();
        let original = fs::read(&staged).unwrap();
        let small = finalize_backend_png(&staged, &png, &avif, &cfg).unwrap();
        assert_eq!(small.path, png);
        assert_eq!(fs::read(&png).unwrap(), original);
        fs::remove_file(&png).unwrap();

        noisy_frame(800, 600)
            .save_with_format(&staged, image::ImageFormat::Png)
            .unwrap();
        assert!(fs::metadata(&staged).unwrap().len() > 1_000_000);
        let large = finalize_backend_png(&staged, &png, &avif, &cfg).unwrap();
        assert_eq!(large.path, avif);
        assert_eq!((large.width, large.height), (800, 600));
        assert!(!png.exists());
        assert!(large.bytes_written < 1_000_000);
        assert_eq!(
            fs::metadata(&avif).unwrap().len(),
            large.bytes_written as u64
        );
        fs::remove_file(staged).unwrap();
        fs::remove_file(avif).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    #[ignore = "generates an HDR gradient for external decoder verification"]
    fn synthetic_hdr_gradient() {
        let (width, height) = (1920, 1080);
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for y in 0..height {
            for x in 0..width {
                // Sweep half-float values up to 12.5 scRGB (1,000 nits).
                let red = (x * 0x4a00 / (width - 1)) as u16;
                let green = (y * 0x4a00 / (height - 1)) as u16;
                rgb.extend_from_slice(&[red, green, 0x3800]);
            }
        }
        let captured = PreparedNativeCapture {
            monitor_name: "Synthetic HDR".into(),
            frame: CapturedFrame {
                width,
                height,
                pixels: CapturedPixels::Rgb16Float(rgb),
            },
            capture_ms: 0,
        };
        let result = encode_and_save(
            captured,
            Path::new("target/synthetic-hdr.avif"),
            &ScreenshotConfig::default(),
        )
        .unwrap();
        assert!(result.is_hdr);
        assert!(result.bytes_written < 8_000_000);
    }

    #[test]
    #[ignore = "slow full-resolution size and decode fixture for release builds"]
    fn synthetic_4k_size_limit() {
        let (width, height) = (3840, 2160);
        let frame = CapturedFrame {
            width,
            height,
            pixels: CapturedPixels::Bgr8Srgb(
                image::DynamicImage::ImageRgba8(noisy_frame(width, height))
                    .into_rgb8()
                    .into_raw(),
            ),
        };
        let captured = PreparedNativeCapture {
            monitor_name: "Synthetic".into(),
            frame,
            capture_ms: 0,
        };
        let start = Instant::now();
        let result = encode_and_save(
            captured,
            Path::new("target/synthetic-4k.avif"),
            &ScreenshotConfig::default(),
        )
        .unwrap();
        println!(
            "4K stress test saved {} bytes in {:?}",
            result.bytes_written,
            start.elapsed()
        );
        assert!(result.bytes_written < 8_000_000);
    }

    #[test]
    #[ignore = "captures a live monitor burst without saving images"]
    fn live_capture_burst() {
        let fg = current_foreground_hwnd();
        let mut times = Vec::new();
        for i in 0..11 {
            let shot = capture_native_frame(fg, &ScreenshotConfig::default(), false)
                .expect("WGC capture failed");
            let pixels = shot.frame.width as usize * shot.frame.height as usize;
            let bytes = match shot.frame.pixels {
                CapturedPixels::HdrPlanes(..) | CapturedPixels::SdrPlanes(..) => {
                    panic!("CPU benchmark unexpectedly used GPU conversion")
                }
                CapturedPixels::Rgb16Float(data) => {
                    assert_eq!(data.len(), pixels * 3);
                    data.len() * 2
                }
                CapturedPixels::Bgr8Srgb(data) => {
                    assert_eq!(data.len(), pixels * 3);
                    data.len()
                }
            };
            println!("shot {i}: {} ms, {bytes} raw bytes", shot.capture_ms);
            times.push(shot.capture_ms);
        }
        times[1..].sort_unstable();
        println!(
            "first {} ms, subsequent median {} ms",
            times[0],
            (times[5] + times[6]) / 2
        );
    }

    #[test]
    #[ignore = "compares live CPU and GPU capture through color conversion, without saving"]
    fn live_color_conversion() {
        let fg = current_foreground_hwnd();
        let mut samples = [Vec::new(), Vec::new()];
        // Alternate paths and discard the first pair (device and shader setup).
        for round in 0..12 {
            for gpu in [false, true] {
                let config = ScreenshotConfig {
                    gpu_color_conversion: gpu,
                    ..Default::default()
                };
                let start = Instant::now();
                let shot = capture_native_frame(fg, &config, false).expect("WGC capture failed");
                let converted = matches!(
                    &shot.frame.pixels,
                    CapturedPixels::HdrPlanes(..) | CapturedPixels::SdrPlanes(..)
                );
                assert_eq!(converted, gpu, "GPU conversion fell back to CPU");
                let planes = std::hint::black_box(prepare_planes(shot.frame, &config));
                let elapsed = start.elapsed();
                if round > 0 {
                    samples[gpu as usize].push(elapsed);
                }
                drop(planes);
            }
        }
        for (label, mut times) in ["CPU", "GPU"].into_iter().zip(samples) {
            times.sort_unstable();
            println!(
                "{label} median time to encoder-ready planes: {:?}",
                times[times.len() / 2]
            );
        }
    }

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
            capture_native_frame(fg, &cfg, false).expect("live WGC monitor capture failed");
        let capture_ms = captured.capture_ms;

        let t_enc = Instant::now();
        let res = encode_and_save(captured, &out_path, &cfg).expect("live AVIF encode/save failed");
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
