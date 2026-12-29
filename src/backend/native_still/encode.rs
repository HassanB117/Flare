//! Both AV1 encoders share the same HDR/SDR metadata and AVIF container writer.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use avif_serialize::{Aviffy, constants as avif_c};
use rav1e::color::{
    ChromaSamplePosition, ChromaSampling, ColorDescription, ColorPrimaries, MatrixCoefficients,
    PixelRange, TransferCharacteristics,
};
use rav1e::config::{Config as Rav1eConfig, EncoderConfig, SpeedSettings};
use rav1e::data::Frame;
use rav1e::prelude::{EncoderStatus, Pixel};

use super::libaom;
use crate::backend::native_still::color::{YuvPlanar8, YuvPlanar10};
use crate::config::{ChromaSubsampling, ScreenshotConfig};

pub(super) struct EncodedScreenshot {
    pub encoder: &'static str,
    pub bytes: Vec<u8>,
    pub quality: u8,
    pub attempts: u8,
}

/// Try the ceiling first. Search lower qualities only if the finished AVIF is too large.
/// Each attempt uses the same uncompressed planes. Never publish an unchecked candidate.
pub(super) fn encode_under_limit(
    cfg: &ScreenshotConfig,
    mut encode: impl FnMut(&ScreenshotConfig) -> Result<Vec<u8>>,
) -> Result<EncodedScreenshot> {
    let limit = cfg.size_limit_bytes();
    let mut trial = cfg.clone();
    let mut low = 1;
    let mut high = cfg.quality.clamp(1, 100);
    let mut best = None;
    let mut attempts = 0;
    trial.quality = high;
    while low <= high {
        let quality = trial.quality;
        attempts += 1;
        let bytes = encode(&trial)?;
        if bytes.len() < limit {
            best = Some((quality, bytes));
            low = quality + 1;
        } else {
            high = quality - 1;
        }
        trial.quality = (low + high) / 2;
    }
    let (quality, bytes) = best.with_context(|| {
        format!(
            "No screenshot saved. Increase the {} MB limit to keep full resolution.",
            cfg.max_size_mb
        )
    })?;
    Ok(EncodedScreenshot {
        encoder: "rav1e",
        bytes,
        quality,
        attempts,
    })
}

/// Maps user-facing visual quality `1..=100` to `rav1e`'s quantizer `1..=255` (lower = higher quality).
pub fn quality_to_quantizer(quality: u8) -> usize {
    let q = quality.clamp(1, 100) as f32;
    (((100.0 - q) * 2.55).round() as usize).clamp(1, 255)
}

fn to_rav1e_subsampling(sub: ChromaSubsampling) -> ChromaSampling {
    match sub {
        ChromaSubsampling::Cs420 => ChromaSampling::Cs420,
        ChromaSubsampling::Cs444 => ChromaSampling::Cs444,
    }
}

fn recommended_tile_count(width: usize, height: usize, threads: usize) -> usize {
    let megapixels = (width * height) as f64 / 1_000_000.0;
    let target = if megapixels >= 6.0 {
        // 4K+
        16
    } else if megapixels >= 2.0 {
        // 1080p / 1440p
        8
    } else if megapixels >= 0.25 {
        4
    } else {
        1
    };
    target.min(threads.max(1))
}

fn build_encoder_config(
    width: usize,
    height: usize,
    bit_depth: usize,
    subsampling: ChromaSubsampling,
    color_description: ColorDescription,
    cfg: &ScreenshotConfig,
    threads: usize,
) -> EncoderConfig {
    let speed = cfg.speed.clamp(1, 10);

    let mut enc = EncoderConfig::with_speed_preset(speed);
    enc.width = width;
    enc.height = height;
    enc.bit_depth = bit_depth;
    enc.chroma_sampling = to_rav1e_subsampling(subsampling);
    enc.chroma_sample_position = ChromaSamplePosition::Unknown;
    enc.pixel_range = PixelRange::Full;
    enc.color_description = Some(color_description);
    enc.still_picture = true;
    enc.low_latency = true;
    enc.tiles = recommended_tile_count(width, height, threads);
    enc.speed_settings = SpeedSettings::from_preset(speed);
    enc
}

fn copy_plane<T: Pixel>(
    frame: &mut Frame<T>,
    plane_idx: usize,
    src: &[T],
    width: usize,
    height: usize,
) {
    let plane = &mut frame.planes[plane_idx];
    for (row_idx, dst_row) in plane.rows_iter_mut().take(height).enumerate() {
        let src_row = &src[row_idx * width..(row_idx + 1) * width];
        dst_row[..width].copy_from_slice(src_row);
    }
}

/// rav1e needs padded planes. Fill them once per shot, release the unpadded
/// planes, and share the immutable frame across independent quality attempts.
fn encode_rav1e<T: Pixel>(
    cfg: &ScreenshotConfig,
    mut planes: [Vec<T>; 3],
    chroma: (usize, usize),
    mut encoder: EncoderConfig,
    mut wrap: impl FnMut(&[u8]) -> Result<Vec<u8>>,
) -> Result<EncodedScreenshot> {
    let mut prepared: Option<Arc<Frame<T>>> = None;
    let (width, height) = (encoder.width, encoder.height);
    let threads = super::screenshot_workers();
    encode_under_limit(cfg, |trial| {
        encoder.quantizer = quality_to_quantizer(trial.quality);
        encoder.min_quantizer = encoder.quantizer.saturating_sub(10) as u8;
        let mut ctx = Rav1eConfig::new()
            .with_encoder_config(encoder.clone())
            .with_threads(threads)
            .new_context::<T>()
            .context("failed to initialize rav1e AV1 encoder context")?;
        let frame = prepared.get_or_insert_with(|| {
            let mut frame = ctx.new_frame();
            for (index, src) in std::mem::take(&mut planes).into_iter().enumerate() {
                let (w, h) = if index == 0 { (width, height) } else { chroma };
                copy_plane(&mut frame, index, &src, w, h);
                // Shared frames are not automatically padded by rav1e.
                // pad() expects luma dimensions for all three planes.
                frame.planes[index].pad(width, height);
            }
            Arc::new(frame)
        });
        ctx.send_frame(Arc::clone(frame))
            .context("failed to submit still frame to rav1e")?;
        ctx.flush();
        loop {
            match ctx.receive_packet() {
                Ok(pkt) => {
                    // Drop codec scratch space before allocating the AVIF.
                    drop(ctx);
                    return wrap(&pkt.data);
                }
                Err(EncoderStatus::NeedMoreData | EncoderStatus::Encoded) => continue,
                Err(EncoderStatus::LimitReached) => {
                    bail!("rav1e reached frame limit before emitting still packet")
                }
                Err(other) => bail!("rav1e encoding failed: {other:?}"),
            }
        }
    })
}

fn configure_aviffy_subsampling(aviffy: &mut Aviffy, subsampling: ChromaSubsampling) {
    match subsampling {
        ChromaSubsampling::Cs420 => {
            aviffy
                .set_chroma_subsampling((true, true))
                .set_seq_profile(0);
        }
        ChromaSubsampling::Cs444 => {
            aviffy
                .set_chroma_subsampling((false, false))
                .set_seq_profile(1);
        }
    }
}

fn encode_planes<T: Pixel + bytemuck::Pod>(
    cfg: &ScreenshotConfig,
    planes: [Vec<T>; 3],
    size: (usize, usize),
    chroma: (usize, usize),
    subsampling: ChromaSubsampling,
    light: Option<(u16, u16)>,
) -> Result<EncodedScreenshot> {
    let (width, height) = size;
    let mut aviffy = Aviffy::new();
    configure_aviffy_subsampling(&mut aviffy, subsampling);
    let (depth, color) = if let Some((max_cll, max_fall)) = light {
        aviffy
            .set_color_primaries(avif_c::ColorPrimaries::Bt2020)
            .set_transfer_characteristics(avif_c::TransferCharacteristics::Smpte2084)
            .set_matrix_coefficients(avif_c::MatrixCoefficients::Bt2020Ncl);
        if max_cll > 0 {
            aviffy.set_content_light_level(max_cll, max_fall);
        }
        (
            10,
            ColorDescription {
                color_primaries: ColorPrimaries::BT2020,
                transfer_characteristics: TransferCharacteristics::SMPTE2084,
                matrix_coefficients: MatrixCoefficients::BT2020NCL,
            },
        )
    } else {
        aviffy
            .set_color_primaries(avif_c::ColorPrimaries::Bt709)
            .set_transfer_characteristics(avif_c::TransferCharacteristics::Srgb)
            .set_matrix_coefficients(avif_c::MatrixCoefficients::Bt709);
        (
            8,
            ColorDescription {
                color_primaries: ColorPrimaries::BT709,
                transfer_characteristics: TransferCharacteristics::SRGB,
                matrix_coefficients: MatrixCoefficients::BT709,
            },
        )
    };
    aviffy.set_full_color_range(true);
    let wrap = |obu: &[u8]| {
        let mut out = Vec::with_capacity(obu.len() + 512);
        aviffy
            .write(&mut out, obu, None, width as u32, height as u32, depth)
            .context("failed to serialize AVIF container")?;
        Ok(out)
    };
    if let Some(result) = libaom::try_encode(
        cfg,
        width,
        height,
        planes.each_ref().map(Vec::as_slice),
        wrap,
    ) {
        return result;
    }
    let encoder = build_encoder_config(
        width,
        height,
        depth as usize,
        subsampling,
        color,
        cfg,
        super::screenshot_workers(),
    );
    encode_rav1e(cfg, planes, chroma, encoder, wrap)
}

pub(super) fn encode_hdr(yuv: YuvPlanar10, cfg: &ScreenshotConfig) -> Result<EncodedScreenshot> {
    encode_planes(
        cfg,
        [yuv.y, yuv.cb, yuv.cr],
        (yuv.width, yuv.height),
        (yuv.chroma_width, yuv.chroma_height),
        yuv.subsampling,
        Some((yuv.max_cll, yuv.max_fall)),
    )
}

pub(super) fn encode_sdr(yuv: YuvPlanar8, cfg: &ScreenshotConfig) -> Result<EncodedScreenshot> {
    encode_planes(
        cfg,
        [yuv.y, yuv.cb, yuv.cr],
        (yuv.width, yuv.height),
        (yuv.chroma_width, yuv.chroma_height),
        yuv.subsampling,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_still::color::{
        convert_bgr8_srgb_to_bt709_8bit, convert_scrgb16f_to_bt2020_pq_10bit,
    };

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[cfg(feature = "native-aom")]
    #[test]
    fn native_aom_handles_odd_dimensions_and_both_color_modes() {
        let (width, height) = (65, 49);
        for chroma_subsampling in [ChromaSubsampling::Cs444, ChromaSubsampling::Cs420] {
            let sub = chroma_subsampling == ChromaSubsampling::Cs420;
            for quality in [100, 78] {
                let cfg = ScreenshotConfig {
                    quality,
                    chroma_subsampling,
                    prefer_libaom: true,
                    ..Default::default()
                };
                let hdr = convert_scrgb16f_to_bt2020_pq_10bit(
                    &[0x3800, 0x3c00, 0x4a00].repeat(width * height),
                    width,
                    height,
                    chroma_subsampling,
                );
                let sdr = convert_bgr8_srgb_to_bt709_8bit(
                    &[15, 95, 201].repeat(width * height),
                    width,
                    height,
                    chroma_subsampling,
                );
                for (encoded, high_depth) in [
                    (encode_hdr(hdr, &cfg).unwrap(), true),
                    (encode_sdr(sdr, &cfg).unwrap(), false),
                ] {
                    assert_eq!(
                        encoded.encoder,
                        if quality == 100 {
                            "libaom-native-allintra"
                        } else {
                            "libaom-native"
                        }
                    );
                    assert_eq!(
                        parse_av1c_box(&encoded.bytes),
                        (u8::from(!sub), high_depth, sub, sub)
                    );
                    assert!(encoded.quality <= quality);
                    assert!(encoded.bytes.len() < cfg.size_limit_bytes());
                }
            }
        }
    }

    #[test]
    fn disabled_fast_path_uses_builtin_encoder() {
        let cfg = ScreenshotConfig {
            prefer_libaom: false,
            ..Default::default()
        };
        let yuv =
            convert_bgr8_srgb_to_bt709_8bit(&[64; 32 * 32 * 3], 32, 32, cfg.chroma_subsampling);
        let encoded = encode_sdr(yuv, &cfg).unwrap();
        assert_eq!(encoded.encoder, "rav1e");
        assert_eq!(parse_av1c_box(&encoded.bytes), (1, false, false, false));
        assert!(encoded.bytes.len() < cfg.size_limit_bytes());
    }

    #[test]
    fn rav1e_retry_matches_a_fresh_frame_at_the_same_quality() {
        let cfg = ScreenshotConfig {
            quality: 2,
            max_size_mb: 1,
            speed: 10,
            ..Default::default()
        };
        let mut encoder = EncoderConfig::with_speed_preset(cfg.speed);
        encoder.width = 65;
        encoder.height = 49;
        encoder.chroma_sampling = ChromaSampling::Cs420;
        encoder.still_picture = true;
        encoder.low_latency = true;
        let planes = || {
            let pattern = |n| (0..n).map(|i| (i * 13 + i / 5) as u8).collect();
            [pattern(65 * 49), pattern(33 * 25), pattern(33 * 25)]
        };
        let mut first = true;
        let retried = encode_rav1e(&cfg, planes(), (33, 25), encoder.clone(), |obu| {
            if std::mem::take(&mut first) {
                // Force a size retry without requiring a multi-megabyte input.
                Ok(vec![0; cfg.size_limit_bytes()])
            } else {
                Ok(obu.to_vec())
            }
        })
        .unwrap();
        assert_eq!((retried.attempts, retried.quality), (2, 1));
        let fresh = encode_rav1e(
            &ScreenshotConfig { quality: 1, ..cfg },
            planes(),
            (33, 25),
            encoder,
            |obu| Ok(obu.to_vec()),
        )
        .unwrap();
        assert_eq!(retried.bytes, fresh.bytes);
    }

    #[test]
    fn accepts_one_byte_under_limit_without_retrying() {
        let cfg = ScreenshotConfig::default();
        let result = encode_under_limit(&cfg, |trial| {
            assert_eq!(trial.quality, 100);
            Ok(vec![0; 7_999_999])
        })
        .unwrap();
        assert_eq!(result.attempts, 1);
        assert_eq!(result.quality, 100);
    }

    #[test]
    fn exact_limit_retries_and_keeps_best_fit_below_user_ceiling() {
        let cfg = ScreenshotConfig {
            quality: 90,
            max_size_mb: 1,
            ..Default::default()
        };
        let mut tried = Vec::new();
        let result = encode_under_limit(&cfg, |trial| {
            tried.push(trial.quality);
            Ok(vec![
                trial.quality;
                260_000 + usize::from(trial.quality) * 10_000
            ])
        })
        .unwrap();
        assert_eq!(tried[0], 90);
        assert!(tried.contains(&74));
        assert!(tried.iter().all(|q| *q <= 90));
        assert_eq!(result.quality, 73);
        assert_eq!(result.bytes.len(), 990_000);
        assert_eq!(result.bytes[0], 73);
        assert!(result.attempts <= 8);
    }

    #[test]
    fn impossible_budget_fails_instead_of_returning_oversized_data() {
        let cfg = ScreenshotConfig {
            max_size_mb: 1,
            ..Default::default()
        };
        let mut last = 0;
        let result = encode_under_limit(&cfg, |trial| {
            last = trial.quality;
            Ok(vec![0; cfg.size_limit_bytes()])
        });
        assert!(result.is_err());
        assert_eq!(last, 1);
    }

    fn parse_av1c_box(avif: &[u8]) -> (u8, bool, bool, bool) {
        let pos = avif
            .windows(4)
            .position(|w| w == b"av1C")
            .expect("missing av1C box in AVIF output");
        let b1 = avif[pos + 5];
        let b2 = avif[pos + 6];
        let seq_profile = (b1 >> 5) & 0x07;
        let high_bitdepth = ((b2 >> 6) & 0x01) != 0;
        let sub_x = ((b2 >> 3) & 0x01) != 0;
        let sub_y = ((b2 >> 2) & 0x01) != 0;
        (seq_profile, high_bitdepth, sub_x, sub_y)
    }

    #[test]
    fn encodes_valid_10bit_hdr_avif_with_bt2020_pq_cicp_box() {
        let width = 32;
        let height = 32;
        // 1000-nit HDR highlight gradient in f16 (0x4a00 = 12.5 scRGB)
        let rgb16f = [0x4a00u16, 0x3c00, 0x3800].repeat(width * height);

        let cfg = ScreenshotConfig {
            speed: 10,
            prefer_libaom: false,
            ..ScreenshotConfig::default()
        };
        let yuv =
            convert_scrgb16f_to_bt2020_pq_10bit(&rgb16f, width, height, cfg.chroma_subsampling);
        let avif = encode_hdr(yuv, &cfg).expect("encode HDR AVIF").bytes;

        // ISO-BMFF ftypavif header
        assert!(contains_bytes(&avif[..32], b"ftypavif"));
        // Default 4:4:4 must declare seq_profile=1, high_bitdepth=true, subsampling=(0, 0)
        assert_eq!(parse_av1c_box(&avif), (1, true, false, false));
        // Explicit colr/nclx box: primaries=9 (0x0009), transfer=16 (0x0010), matrix=9 (0x0009), full_range=0x80
        let expected_nclx = [
            b'c', b'o', b'l', b'r', b'n', b'c', b'l', b'x', 0x00, 0x09, 0x00, 0x10, 0x00, 0x09,
            0x80,
        ];
        assert!(
            contains_bytes(&avif, &expected_nclx),
            "missing expected BT.2020 PQ CICP colr/nclx box in AVIF output"
        );
        // Verify HDR Content Light Level (clli) metadata box is emitted
        assert!(
            contains_bytes(&avif, b"clli"),
            "missing expected HDR clli box in AVIF output"
        );

        // 4:2:0 must declare seq_profile=0, high_bitdepth=true, subsampling=(1, 1)
        let cfg_420 = ScreenshotConfig {
            speed: 10,
            prefer_libaom: false,
            chroma_subsampling: ChromaSubsampling::Cs420,
            ..ScreenshotConfig::default()
        };
        let yuv_420 =
            convert_scrgb16f_to_bt2020_pq_10bit(&rgb16f, width, height, cfg_420.chroma_subsampling);
        let avif_420 = encode_hdr(yuv_420, &cfg_420)
            .expect("encode HDR 420 AVIF")
            .bytes;
        assert_eq!(parse_av1c_box(&avif_420), (0, true, true, true));
    }

    #[test]
    fn encodes_valid_sdr_avif_with_bt709_srgb_cicp_box() {
        let width = 32;
        let height = 32;
        let bgr = [220u8, 140, 40].repeat(width * height);

        let cfg = ScreenshotConfig {
            speed: 10,
            prefer_libaom: false,
            ..ScreenshotConfig::default()
        };
        let yuv = convert_bgr8_srgb_to_bt709_8bit(&bgr, width, height, cfg.chroma_subsampling);
        let avif = encode_sdr(yuv, &cfg).expect("encode SDR AVIF").bytes;

        assert!(contains_bytes(&avif[..32], b"ftypavif"));
        // Default 8-bit 4:4:4 must declare seq_profile=1, high_bitdepth=false, subsampling=(0, 0)
        assert_eq!(parse_av1c_box(&avif), (1, false, false, false));
        // Explicit colr/nclx box: primaries=1 (0x0001), transfer=13 (0x000d), matrix=1 (0x0001), full_range=0x80
        let expected_nclx = [
            b'c', b'o', b'l', b'r', b'n', b'c', b'l', b'x', 0x00, 0x01, 0x00, 0x0d, 0x00, 0x01,
            0x80,
        ];
        assert!(
            contains_bytes(&avif, &expected_nclx),
            "missing expected BT.709 sRGB CICP colr/nclx box in AVIF output"
        );
    }
}
