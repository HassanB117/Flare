//! Single-frame libaom encoder. The image descriptor borrows Flare's YUV planes.
//! No external process or intermediate raw frame is needed.

use std::ptr;

use anyhow::{Result, bail, ensure};
use bytemuck::Pod;
use libaom_sys as aom;

use super::{ChromaSubsampling, Frame, ScreenshotConfig, speed};

struct Encoder(aom::aom_codec_ctx_t);

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: constructed only after successful init, destroyed exactly once.
        unsafe { aom::aom_codec_destroy(&mut self.0) };
    }
}

fn check(status: aom::aom_codec_err_t, operation: &str) -> Result<()> {
    ensure!(
        status == aom::AOM_CODEC_OK,
        "{operation} failed with libaom status {status}"
    );
    Ok(())
}

pub(super) fn with_packet<T: Pod, R>(
    frame: &Frame<'_, T>,
    cfg: &ScreenshotConfig,
    crf: u8,
    all_intra: bool,
    read: impl FnOnce(&[u8]) -> Result<R>,
) -> Result<R> {
    let (w, h) = (frame.width, frame.height);
    ensure!(
        (1..=65535).contains(&w) && (1..=65535).contains(&h),
        "invalid AV1 dimensions"
    );
    let hdr = size_of::<T>() == 2;
    ensure!(
        size_of::<T>() == 1 || (hdr && align_of::<T>() >= 2),
        "invalid sample type"
    );
    let sub = cfg.chroma_subsampling == ChromaSubsampling::Cs420;
    let scale = if sub { 2 } else { 1 };
    let cw = w.div_ceil(scale);
    let chroma = cw * h.div_ceil(scale);
    ensure!(
        frame.planes.each_ref().map(|p| p.len()) == [w * h, chroma, chroma],
        "invalid YUV plane lengths"
    );

    let (cp, tc, mc) = if hdr {
        (
            aom::AOM_CICP_CP_BT_2020,
            aom::AOM_CICP_TC_SMPTE_2084,
            aom::AOM_CICP_MC_BT_2020_NCL,
        )
    } else {
        (
            aom::AOM_CICP_CP_BT_709,
            aom::AOM_CICP_TC_SRGB,
            aom::AOM_CICP_MC_BT_709,
        )
    };
    let fmt = match (sub, hdr) {
        (true, false) => aom::AOM_IMG_FMT_I420,
        (true, true) => aom::AOM_IMG_FMT_I42016,
        (false, false) => aom::AOM_IMG_FMT_I444,
        (false, true) => aom::AOM_IMG_FMT_I44416,
    };
    let depth = if hdr {
        aom::AOM_BITS_10
    } else {
        aom::AOM_BITS_8
    };
    let image = aom::aom_image_t {
        fmt,
        cp,
        tc,
        mc,
        range: aom::AOM_CR_FULL_RANGE,
        w: w as u32,
        h: h as u32,
        d_w: w as u32,
        d_h: h as u32,
        r_w: w as u32,
        r_h: h as u32,
        bit_depth: depth,
        x_chroma_shift: u32::from(sub),
        y_chroma_shift: u32::from(sub),
        planes: frame.planes.map(|p| p.as_ptr().cast_mut().cast()),
        stride: [w, cw, cw].map(|n| (n * size_of::<T>()) as i32),
        // SAFETY: remaining fields are integer flags and nullable pointers.
        // In particular libaom must never free the caller-owned planes.
        ..unsafe { std::mem::zeroed() }
    };

    let usage = if all_intra {
        aom::AOM_USAGE_ALL_INTRA
    } else {
        aom::AOM_USAGE_GOOD_QUALITY
    };
    let flags = if hdr {
        aom::AOM_CODEC_USE_HIGHBITDEPTH
    } else {
        0
    };
    // SAFETY: C PODs with no references. libaom initializes the configuration
    // and context before use. All calls are synchronous on this worker.
    let mut config: aom::aom_codec_enc_cfg_t = unsafe { std::mem::zeroed() };
    let mut ctx: aom::aom_codec_ctx_t = unsafe { std::mem::zeroed() };
    let iface = unsafe { aom::aom_codec_av1_cx() };
    check(
        unsafe { aom::aom_codec_enc_config_default(iface, &mut config, usage) },
        "config",
    )?;
    config.g_w = image.w;
    config.g_h = image.h;
    config.g_profile = u32::from(!sub);
    config.g_input_bit_depth = depth;
    config.g_bit_depth = depth;
    config.g_threads = super::super::screenshot_workers() as u32;
    config.g_limit = 1;
    config.g_lag_in_frames = 0;
    config.kf_max_dist = 0;
    config.rc_end_usage = aom::AOM_Q;
    config.rc_min_quantizer = 0;
    config.rc_max_quantizer = 63;
    check(
        unsafe {
            aom::aom_codec_enc_init_ver(
                &mut ctx,
                iface,
                &config,
                flags as _,
                aom::AOM_ENCODER_ABI_VERSION as i32,
            )
        },
        "init",
    )?;
    let mut encoder = Encoder(ctx);
    // The C variadic controls take either int or unsigned int, as specified
    // in aomcx.h. Keep the argument type explicit for each control.
    macro_rules! control {
        ($name:ident,$value:expr) => {
            check(
                unsafe { aom::aom_codec_control(&mut encoder.0, aom::$name as i32, $value) },
                stringify!($name),
            )?
        };
    }
    control!(AOME_SET_CPUUSED, i32::from(speed(cfg, crf)));
    control!(AOME_SET_CQ_LEVEL, u32::from(crf));
    control!(AV1E_SET_LOSSLESS, u32::from(crf == 0));
    control!(AV1E_SET_ROW_MT, 1u32);
    control!(AV1E_SET_TILE_COLUMNS, frame.tile_log2());
    control!(AV1E_SET_TILE_ROWS, frame.tile_log2());
    control!(AV1E_SET_COLOR_PRIMARIES, cp as i32);
    control!(AV1E_SET_TRANSFER_CHARACTERISTICS, tc as i32);
    control!(AV1E_SET_MATRIX_COEFFICIENTS, mc as i32);
    control!(AV1E_SET_COLOR_RANGE, aom::AOM_CR_FULL_RANGE as i32);

    // SAFETY: libaom reads a const image. Each checked plane covers all its
    // rows with the specified stride and outlives the encoder. Zero lag and
    // a single still frame require no delayed-frame queue.
    check(
        unsafe { aom::aom_codec_encode(&mut encoder.0, &image, 0, 1, 0) },
        "encode",
    )?;
    let mut iter = ptr::null();
    loop {
        let packet = unsafe { aom::aom_codec_get_cx_data(&mut encoder.0, &mut iter) };
        if packet.is_null() {
            bail!("no AV1 frame returned");
        }
        // SAFETY: inspect the union only for a frame. Consume the payload before
        // any subsequent libaom call, including the encoder destructor.
        if unsafe { (*packet).kind } == aom::AOM_CODEC_CX_FRAME_PKT {
            let data = unsafe { (*packet).data.frame };
            ensure!(
                !data.buf.is_null() && data.sz <= isize::MAX as usize,
                "invalid AV1 packet"
            );
            let bytes = unsafe { std::slice::from_raw_parts(data.buf.cast::<u8>(), data.sz) };
            return read(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_short_chroma_before_encoding() {
        let frame = Frame {
            width: 3,
            height: 3,
            planes: [&[0u16; 9], &[0; 3], &[0; 4]],
        };
        let cfg = ScreenshotConfig {
            chroma_subsampling: ChromaSubsampling::Cs420,
            ..Default::default()
        };
        assert!(with_packet(&frame, &cfg, 0, true, |_| Ok(())).is_err());
    }
}
