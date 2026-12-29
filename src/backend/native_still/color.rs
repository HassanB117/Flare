//! Color-space conversions for native HDR (scRGB -> 10-bit BT.2020 PQ) and SDR (sRGB -> BT.709).
//!
//! Pure Rust, zero unsafe, and parallelized across CPU cores via `std::thread::scope`.

use std::sync::OnceLock;

use crate::config::ChromaSubsampling;

/// Full-range 10-bit YCbCr planar frame (values in `0..=1023`), ready for `rav1e`.
#[derive(Debug, Clone)]
pub struct YuvPlanar10 {
    pub width: usize,
    pub height: usize,
    pub subsampling: ChromaSubsampling,
    pub y: Vec<u16>,
    pub cb: Vec<u16>,
    pub cr: Vec<u16>,
    pub chroma_width: usize,
    pub chroma_height: usize,
    /// Peak pixel luminance in cd/m² (nits) for HDR `clli` (MaxCLL) metadata.
    pub max_cll: u16,
    /// Frame-average pixel luminance in cd/m² (nits) for HDR `clli` (MaxFALL) metadata.
    pub max_fall: u16,
}

/// Full-range 8-bit YCbCr planar frame (values in `0..=255`), ready for `rav1e`.
#[derive(Debug, Clone)]
pub struct YuvPlanar8 {
    pub width: usize,
    pub height: usize,
    pub subsampling: ChromaSubsampling,
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
    pub chroma_width: usize,
    pub chroma_height: usize,
}

/// Converts a single IEEE 754 binary16 (half-precision float) bit pattern to `f32`.
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits >> 15) as u32) << 31;
    let exp = ((bits >> 10) & 0x1f) as u32;
    let mant = (bits & 0x03ff) as u32;

    let f32_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal half-precision value: normalize into f32
            let mut m = mant;
            let mut e = 127 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        // Inf or NaN
        sign | (0xff << 23) | (mant << 13)
    } else {
        // Normal half-precision value
        sign | ((exp + (127 - 15)) << 23) | (mant << 13)
    };

    f32::from_bits(f32_bits)
}

/// Lazily initialized 65,536-entry `f16 -> f32` lookup table (256 KB, allocated on first HDR capture).
fn f16_lut() -> &'static [f32; 65536] {
    static LUT: OnceLock<Box<[f32; 65536]>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = vec![0.0f32; 65536].into_boxed_slice();
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = f16_to_f32(i as u16);
        }
        table.try_into().expect("f16 LUT has 65536 entries")
    })
}

/// Exact ITU-R BT.2087 linear BT.709 (Windows DWM scRGB) -> linear BT.2020 matrix.
///
/// Negative scRGB inputs are preserved *before* the matrix multiply so wide-gamut colors
/// (DCI-P3 / Rec. 2020) transform accurately into BT.2020 without premature clipping.
#[inline]
pub fn scrgb_to_bt2020_linear(r: f32, g: f32, b: f32) -> [f32; 3] {
    let r = if r.is_finite() { r } else { 0.0 };
    let g = if g.is_finite() { g } else { 0.0 };
    let b = if b.is_finite() { b } else { 0.0 };

    let r2020 = 0.6274039 * r + 0.329_283 * g + 0.0433131 * b;
    let g2020 = 0.0690973 * r + 0.9195404 * g + 0.0113623 * b;
    let b2020 = 0.0163914 * r + 0.0880133 * g + 0.8955953 * b;

    // Clamp to valid physical BT.2020 luminance range [0, 10000 nits] in scRGB units (1.0 = 80 nits)
    [
        r2020.clamp(0.0, 125.0),
        g2020.clamp(0.0, 125.0),
        b2020.clamp(0.0, 125.0),
    ]
}

/// SMPTE ST.2084 (PQ) inverse EOTF mapping linear scRGB luminance (where `1.0 = 80 nits`) to `[0.0, 1.0]`.
#[inline]
pub fn scrgb_linear_to_pq(scrgb_val: f32) -> f32 {
    const M1: f64 = 2610.0 / 16384.0;
    const M2: f64 = (2523.0 / 4096.0) * 128.0;
    const C1: f64 = 3424.0 / 4096.0;
    const C2: f64 = (2413.0 / 4096.0) * 32.0;
    const C3: f64 = (2392.0 / 4096.0) * 32.0;

    // 1.0 scRGB = 80 nits; ST.2084 peak = 10,000 nits -> scale factor = 80 / 10000 = 0.008
    let l = ((scrgb_val as f64) * 0.008).clamp(0.0, 1.0);
    if l <= 0.0 {
        return 0.0;
    }
    let y = l.powf(M1);
    let num = C1 + C2 * y;
    let den = 1.0 + C3 * y;
    (num / den).powf(M2).clamp(0.0, 1.0) as f32
}

// Use the exponent and top eight mantissa bits as a table index. This keeps
// samples dense near black and replaces six powf calls per pixel with interpolation.
struct PqTable(Box<[f32]>);

impl PqTable {
    const SHIFT: u32 = 23 - 8;

    fn get() -> &'static Self {
        static TABLE: OnceLock<PqTable> = OnceLock::new();
        TABLE.get_or_init(|| {
            let end = (125.0_f32.to_bits() >> Self::SHIFT) + 1;
            Self(
                (0..=end)
                    .map(|i| scrgb_linear_to_pq(f32::from_bits(i << Self::SHIFT)))
                    .collect(),
            )
        })
    }

    // The BT.2020 matrix already clamps each channel to 0..=125 scRGB.
    #[inline]
    fn sample(&self, linear: f32) -> f32 {
        let bits = linear.to_bits() & 0x7fff_ffff; // include negative zero
        let index = (bits >> Self::SHIFT) as usize;
        let scale = 1 << Self::SHIFT;
        let fraction = (bits & (scale - 1)) as f32 / scale as f32;
        let base = self.0[index];
        base + fraction * (self.0[index + 1] - base)
    }
}

/// Converts normalized BT.2020 PQ RGB `[0.0, 1.0]` to full-range 10-bit BT.2020 NCL YCbCr (`0..=1023`).
#[inline]
pub fn bt2020_rgb_to_ycbcr_10bit_full(r: f32, g: f32, b: f32) -> (u16, u16, u16) {
    const KR: f64 = 0.2627;
    const KG: f64 = 0.6780;
    const KB: f64 = 0.0593;
    const INV_CB: f64 = 1.0 / (2.0 * (1.0 - KB));
    const INV_CR: f64 = 1.0 / (2.0 * (1.0 - KR));

    let r = r as f64;
    let g = g as f64;
    let b = b as f64;

    let y = KR * r + KG * g + KB * b;
    let cb = (b - y) * INV_CB;
    let cr = (r - y) * INV_CR;

    let y10 = (y * 1023.0).round().clamp(0.0, 1023.0) as u16;
    let cb10 = (cb * 1023.0 + 512.0).round().clamp(0.0, 1023.0) as u16;
    let cr10 = (cr * 1023.0 + 512.0).round().clamp(0.0, 1023.0) as u16;
    (y10, cb10, cr10)
}

/// Converts 8-bit sRGB (R, G, B) to full-range 8-bit BT.709 YCbCr (`0..=255`).
#[inline]
pub fn bt709_rgb8_to_ycbcr_8bit_full(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    const KR: f32 = 0.2126;
    const KG: f32 = 0.7152;
    const KB: f32 = 0.0722;
    const INV_CB: f32 = 1.0 / (2.0 * (1.0 - KB));
    const INV_CR: f32 = 1.0 / (2.0 * (1.0 - KR));

    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;

    let y = KR * rf + KG * gf + KB * bf;
    let cb = (bf - y) * INV_CB;
    let cr = (rf - y) * INV_CR;

    let y8 = (y * 255.0).round().clamp(0.0, 255.0) as u8;
    let cb8 = (cb * 255.0 + 128.0).round().clamp(0.0, 255.0) as u8;
    let cr8 = (cr * 255.0 + 128.0).round().clamp(0.0, 255.0) as u8;
    (y8, cb8, cr8)
}

/// Converts a tightly packed `RGB16F` scRGB frame into a 10-bit BT.2020 PQ planar YCbCr frame.
pub fn convert_scrgb16f_to_bt2020_pq_10bit(
    rgb16f: &[u16],
    width: usize,
    height: usize,
    subsampling: ChromaSubsampling,
) -> YuvPlanar10 {
    assert_eq!(rgb16f.len(), width * height * 3);
    let lut = f16_lut();
    let pq = PqTable::get();

    let (chroma_width, chroma_height) = match subsampling {
        ChromaSubsampling::Cs420 => (width.div_ceil(2), height.div_ceil(2)),
        ChromaSubsampling::Cs444 => (width, height),
    };

    let mut y_plane = vec![0u16; width * height];
    let mut cb_plane = vec![0u16; chroma_width * chroma_height];
    let mut cr_plane = vec![0u16; chroma_width * chroma_height];

    let workers = super::screenshot_workers();

    let (max_nits, sum_nits): (f32, f64) = match subsampling {
        ChromaSubsampling::Cs444 => {
            let rows_per_chunk = height.div_ceil(workers).max(1);
            std::thread::scope(|s| {
                let mut y_rest = y_plane.as_mut_slice();
                let mut cb_rest = cb_plane.as_mut_slice();
                let mut cr_rest = cr_plane.as_mut_slice();
                let mut row_start = 0;
                let mut handles = Vec::new();

                while row_start < height {
                    let row_end = (row_start + rows_per_chunk).min(height);
                    let row_count = row_end - row_start;
                    let pix_count = row_count * width;

                    let (y_chunk, y_next) = y_rest.split_at_mut(pix_count);
                    let (cb_chunk, cb_next) = cb_rest.split_at_mut(pix_count);
                    let (cr_chunk, cr_next) = cr_rest.split_at_mut(pix_count);
                    y_rest = y_next;
                    cb_rest = cb_next;
                    cr_rest = cr_next;

                    let src_chunk = &rgb16f[row_start * width * 3..row_end * width * 3];
                    handles.push(s.spawn(move || {
                        let mut local_max: f32 = 0.0;
                        let mut local_sum: f64 = 0.0;
                        for idx in 0..pix_count {
                            let base = idx * 3;
                            let r = lut[src_chunk[base] as usize];
                            let g = lut[src_chunk[base + 1] as usize];
                            let b = lut[src_chunk[base + 2] as usize];
                            let lin = scrgb_to_bt2020_linear(r, g, b);
                            let px_max = lin[0].max(lin[1]).max(lin[2]) * 80.0;
                            if px_max > local_max {
                                local_max = px_max;
                            }
                            local_sum += (0.2627 * lin[0] as f64
                                + 0.6780 * lin[1] as f64
                                + 0.0593 * lin[2] as f64)
                                * 80.0;
                            let pr = pq.sample(lin[0]);
                            let pg = pq.sample(lin[1]);
                            let pb = pq.sample(lin[2]);
                            let (y, cb, cr) = bt2020_rgb_to_ycbcr_10bit_full(pr, pg, pb);
                            y_chunk[idx] = y;
                            cb_chunk[idx] = cb;
                            cr_chunk[idx] = cr;
                        }
                        (local_max, local_sum)
                    }));

                    row_start = row_end;
                }

                let mut out_max: f32 = 0.0;
                let mut out_sum: f64 = 0.0;
                for h in handles {
                    if let Ok((m, sum)) = h.join() {
                        if m > out_max {
                            out_max = m;
                        }
                        out_sum += sum;
                    }
                }
                (out_max, out_sum)
            })
        }
        ChromaSubsampling::Cs420 => {
            // Process pairs of rows (2 luma rows -> 1 chroma row) in parallel across cores
            let chroma_rows_per_chunk = chroma_height.div_ceil(workers).max(1);
            std::thread::scope(|s| {
                let mut y_rest = y_plane.as_mut_slice();
                let mut cb_rest = cb_plane.as_mut_slice();
                let mut cr_rest = cr_plane.as_mut_slice();
                let mut cy_start = 0;
                let mut handles = Vec::new();

                while cy_start < chroma_height {
                    let cy_end = (cy_start + chroma_rows_per_chunk).min(chroma_height);
                    let cy_count = cy_end - cy_start;
                    let luma_row_start = cy_start * 2;
                    let luma_row_end = (cy_end * 2).min(height);
                    let luma_rows = luma_row_end - luma_row_start;

                    let (y_chunk, y_next) = y_rest.split_at_mut(luma_rows * width);
                    let (cb_chunk, cb_next) = cb_rest.split_at_mut(cy_count * chroma_width);
                    let (cr_chunk, cr_next) = cr_rest.split_at_mut(cy_count * chroma_width);
                    y_rest = y_next;
                    cb_rest = cb_next;
                    cr_rest = cr_next;

                    let src_chunk = &rgb16f[luma_row_start * width * 3..luma_row_end * width * 3];

                    handles.push(s.spawn(move || {
                        let mut local_max: f32 = 0.0;
                        let mut local_sum: f64 = 0.0;
                        let mut decode_pq =
                            |src: &[u16], offset: usize, count_stats: bool| -> (u16, u16, u16) {
                                let r = lut[src[offset] as usize];
                                let g = lut[src[offset + 1] as usize];
                                let b = lut[src[offset + 2] as usize];
                                let lin = scrgb_to_bt2020_linear(r, g, b);
                                if count_stats {
                                    let px_max = lin[0].max(lin[1]).max(lin[2]) * 80.0;
                                    if px_max > local_max {
                                        local_max = px_max;
                                    }
                                    local_sum += (0.2627 * lin[0] as f64
                                        + 0.6780 * lin[1] as f64
                                        + 0.0593 * lin[2] as f64)
                                        * 80.0;
                                }
                                let pr = pq.sample(lin[0]);
                                let pg = pq.sample(lin[1]);
                                let pb = pq.sample(lin[2]);
                                bt2020_rgb_to_ycbcr_10bit_full(pr, pg, pb)
                            };

                        for local_cy in 0..cy_count {
                            let r0 = local_cy * 2;
                            let has_r1 = r0 + 1 < luma_rows;
                            let r1 = if has_r1 { r0 + 1 } else { r0 };

                            let c_row_off = local_cy * chroma_width;
                            for cx in 0..chroma_width {
                                let x0 = cx * 2;
                                let has_x1 = x0 + 1 < width;
                                let x1 = if has_x1 { x0 + 1 } else { x0 };

                                let p00 = decode_pq(src_chunk, (r0 * width + x0) * 3, true);
                                y_chunk[r0 * width + x0] = p00.0;

                                let p01 = if has_x1 {
                                    let p = decode_pq(src_chunk, (r0 * width + x1) * 3, true);
                                    y_chunk[r0 * width + x1] = p.0;
                                    p
                                } else {
                                    p00
                                };

                                let p10 = if has_r1 {
                                    let p = decode_pq(src_chunk, (r1 * width + x0) * 3, true);
                                    y_chunk[r1 * width + x0] = p.0;
                                    p
                                } else {
                                    p00
                                };

                                let p11 = if has_r1 && has_x1 {
                                    let p = decode_pq(src_chunk, (r1 * width + x1) * 3, true);
                                    y_chunk[r1 * width + x1] = p.0;
                                    p
                                } else if has_r1 {
                                    p10
                                } else {
                                    p01
                                };

                                cb_chunk[c_row_off + cx] = ((p00.1 as u32
                                    + p01.1 as u32
                                    + p10.1 as u32
                                    + p11.1 as u32
                                    + 2)
                                    / 4)
                                    as u16;
                                cr_chunk[c_row_off + cx] = ((p00.2 as u32
                                    + p01.2 as u32
                                    + p10.2 as u32
                                    + p11.2 as u32
                                    + 2)
                                    / 4)
                                    as u16;
                            }
                        }
                        (local_max, local_sum)
                    }));

                    cy_start = cy_end;
                }

                let mut out_max: f32 = 0.0;
                let mut out_sum: f64 = 0.0;
                for h in handles {
                    if let Ok((m, sum)) = h.join() {
                        if m > out_max {
                            out_max = m;
                        }
                        out_sum += sum;
                    }
                }
                (out_max, out_sum)
            })
        }
    };

    let pixel_count = (width * height).max(1) as f64;
    let max_cll = max_nits.round().clamp(0.0, 10_000.0) as u16;
    let max_fall = (sum_nits / pixel_count).round().clamp(0.0, max_cll as f64) as u16;

    YuvPlanar10 {
        width,
        height,
        subsampling,
        y: y_plane,
        cb: cb_plane,
        cr: cr_plane,
        chroma_width,
        chroma_height,
        max_cll,
        max_fall,
    }
}

/// Converts a tightly packed `BGR8` sRGB frame into an 8-bit BT.709 planar YCbCr frame.
pub fn convert_bgr8_srgb_to_bt709_8bit(
    bgr8: &[u8],
    width: usize,
    height: usize,
    subsampling: ChromaSubsampling,
) -> YuvPlanar8 {
    assert_eq!(bgr8.len(), width * height * 3);

    let (chroma_width, chroma_height) = match subsampling {
        ChromaSubsampling::Cs420 => (width.div_ceil(2), height.div_ceil(2)),
        ChromaSubsampling::Cs444 => (width, height),
    };

    let mut y_plane = vec![0u8; width * height];
    let mut cb_plane = vec![0u8; chroma_width * chroma_height];
    let mut cr_plane = vec![0u8; chroma_width * chroma_height];

    let workers = super::screenshot_workers();

    match subsampling {
        ChromaSubsampling::Cs444 => {
            let rows_per_chunk = height.div_ceil(workers).max(1);
            std::thread::scope(|s| {
                let mut y_rest = y_plane.as_mut_slice();
                let mut cb_rest = cb_plane.as_mut_slice();
                let mut cr_rest = cr_plane.as_mut_slice();
                let mut row_start = 0;

                while row_start < height {
                    let row_end = (row_start + rows_per_chunk).min(height);
                    let pix_count = (row_end - row_start) * width;

                    let (y_chunk, y_next) = y_rest.split_at_mut(pix_count);
                    let (cb_chunk, cb_next) = cb_rest.split_at_mut(pix_count);
                    let (cr_chunk, cr_next) = cr_rest.split_at_mut(pix_count);
                    y_rest = y_next;
                    cb_rest = cb_next;
                    cr_rest = cr_next;

                    let src_chunk = &bgr8[row_start * width * 3..row_end * width * 3];
                    s.spawn(move || {
                        for idx in 0..pix_count {
                            let base = idx * 3;
                            let (y, cb, cr) = bt709_rgb8_to_ycbcr_8bit_full(
                                src_chunk[base + 2],
                                src_chunk[base + 1],
                                src_chunk[base],
                            );
                            y_chunk[idx] = y;
                            cb_chunk[idx] = cb;
                            cr_chunk[idx] = cr;
                        }
                    });

                    row_start = row_end;
                }
            });
        }
        ChromaSubsampling::Cs420 => {
            let chroma_rows_per_chunk = chroma_height.div_ceil(workers).max(1);
            std::thread::scope(|s| {
                let mut y_rest = y_plane.as_mut_slice();
                let mut cb_rest = cb_plane.as_mut_slice();
                let mut cr_rest = cr_plane.as_mut_slice();
                let mut cy_start = 0;

                while cy_start < chroma_height {
                    let cy_end = (cy_start + chroma_rows_per_chunk).min(chroma_height);
                    let cy_count = cy_end - cy_start;
                    let luma_row_start = cy_start * 2;
                    let luma_row_end = (cy_end * 2).min(height);
                    let luma_rows = luma_row_end - luma_row_start;

                    let (y_chunk, y_next) = y_rest.split_at_mut(luma_rows * width);
                    let (cb_chunk, cb_next) = cb_rest.split_at_mut(cy_count * chroma_width);
                    let (cr_chunk, cr_next) = cr_rest.split_at_mut(cy_count * chroma_width);
                    y_rest = y_next;
                    cb_rest = cb_next;
                    cr_rest = cr_next;

                    let src_chunk = &bgr8[luma_row_start * width * 3..luma_row_end * width * 3];

                    s.spawn(move || {
                        let decode = |src: &[u8], offset: usize| -> (u8, u8, u8) {
                            bt709_rgb8_to_ycbcr_8bit_full(
                                src[offset + 2],
                                src[offset + 1],
                                src[offset],
                            )
                        };

                        for local_cy in 0..cy_count {
                            let r0 = local_cy * 2;
                            let has_r1 = r0 + 1 < luma_rows;
                            let r1 = if has_r1 { r0 + 1 } else { r0 };

                            let c_row_off = local_cy * chroma_width;
                            for cx in 0..chroma_width {
                                let x0 = cx * 2;
                                let has_x1 = x0 + 1 < width;
                                let x1 = if has_x1 { x0 + 1 } else { x0 };

                                let p00 = decode(src_chunk, (r0 * width + x0) * 3);
                                y_chunk[r0 * width + x0] = p00.0;

                                let p01 = if has_x1 {
                                    let p = decode(src_chunk, (r0 * width + x1) * 3);
                                    y_chunk[r0 * width + x1] = p.0;
                                    p
                                } else {
                                    p00
                                };

                                let p10 = if has_r1 {
                                    let p = decode(src_chunk, (r1 * width + x0) * 3);
                                    y_chunk[r1 * width + x0] = p.0;
                                    p
                                } else {
                                    p00
                                };

                                let p11 = if has_r1 && has_x1 {
                                    let p = decode(src_chunk, (r1 * width + x1) * 3);
                                    y_chunk[r1 * width + x1] = p.0;
                                    p
                                } else if has_r1 {
                                    p10
                                } else {
                                    p01
                                };

                                cb_chunk[c_row_off + cx] = ((p00.1 as u16
                                    + p01.1 as u16
                                    + p10.1 as u16
                                    + p11.1 as u16
                                    + 2)
                                    / 4)
                                    as u8;
                                cr_chunk[c_row_off + cx] = ((p00.2 as u16
                                    + p01.2 as u16
                                    + p10.2 as u16
                                    + p11.2 as u16
                                    + 2)
                                    / 4)
                                    as u8;
                            }
                        }
                    });

                    cy_start = cy_end;
                }
            });
        }
    }

    YuvPlanar8 {
        width,
        height,
        subsampling,
        y: y_plane,
        cb: cb_plane,
        cr: cr_plane,
        chroma_width,
        chroma_height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_decoding_matches_ieee754() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x3c00), 1.0); // 80 nits in scRGB
        assert_eq!(f16_to_f32(0xbc00), -1.0);
        assert_eq!(f16_to_f32(0x4a00), 12.0); // 960 nits in scRGB
        assert_eq!(f16_to_f32(0x4a40), 12.5); // 1000 nits in scRGB
        assert!((f16_to_f32(0x0001) - 5.960_464_5e-8).abs() < 1e-12); // smallest positive subnormal
        assert!(f16_to_f32(0x7c00).is_infinite());
        assert!(f16_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn scrgb_to_bt2020_preserves_d65_white_and_wide_gamut() {
        // D65 white at 1000 nits (scRGB 12.5) must stay exact neutral white in BT.2020
        let white = scrgb_to_bt2020_linear(12.5, 12.5, 12.5);
        for c in white {
            assert!((c - 12.5).abs() < 1e-4, "expected 12.5, got {c}");
        }

        // Wide-gamut color with negative scRGB blue channel should remain positive in BT.2020
        let wide_green = scrgb_to_bt2020_linear(0.0, 1.0, -0.05);
        assert!(wide_green[1] > 0.9);
        assert!(wide_green[2] > 0.0);
    }

    #[test]
    fn pq_oetf_matches_smpte_st2084_reference_points() {
        assert_eq!(scrgb_linear_to_pq(0.0), 0.0);
        // 80 nits (scRGB 1.0) -> ~0.48586
        assert!((scrgb_linear_to_pq(1.0) - 0.48586).abs() < 1e-4);
        // 100 nits (scRGB 1.25) -> ~0.50808
        assert!((scrgb_linear_to_pq(1.25) - 0.50808).abs() < 1e-4);
        // 1000 nits (scRGB 12.5) -> ~0.75183
        assert!((scrgb_linear_to_pq(12.5) - 0.75183).abs() < 1e-4);
        // 10000 nits (scRGB 125.0) -> 1.0
        assert!((scrgb_linear_to_pq(125.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn pq_interpolation_tracks_reference_across_hdr_range() {
        let table = PqTable::get();
        assert_eq!(table.sample(-0.0), 0.0);
        assert_eq!(table.sample(125.0), 1.0);
        for bits in (0..125.0_f32.to_bits()).step_by(4093) {
            let value = f32::from_bits(bits);
            let error = (table.sample(value) - scrgb_linear_to_pq(value)).abs();
            assert!(error * 1023.0 < 0.001, "scRGB {value}, error {error}");
        }
    }

    #[test]
    fn neutral_gray_produces_neutral_chroma_in_hdr_and_sdr() {
        let (y10, cb10, cr10) = bt2020_rgb_to_ycbcr_10bit_full(0.5, 0.5, 0.5);
        assert_eq!(y10, 512);
        assert_eq!(cb10, 512);
        assert_eq!(cr10, 512);

        let (y8, cb8, cr8) = bt709_rgb8_to_ycbcr_8bit_full(128, 128, 128);
        assert_eq!(y8, 128);
        assert_eq!(cb8, 128);
        assert_eq!(cr8, 128);
    }

    #[test]
    fn packed_pixels_preserve_row_and_channel_order() {
        let bgr = [
            0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 0, 0, 0, 64, 64, 64,
        ];
        let rgb = [
            0x3c00, 0, 0, 0, 0x3c00, 0, 0, 0, 0x3c00, 0, 0, 0, 0x3c00, 0x3c00, 0x3c00, 0, 0, 0,
        ];
        for mode in [ChromaSubsampling::Cs444, ChromaSubsampling::Cs420] {
            let sdr = convert_bgr8_srgb_to_bt709_8bit(&bgr, 3, 2, mode);
            assert_eq!(sdr.y, [54, 182, 18, 255, 0, 64]);
            let hdr = convert_scrgb16f_to_bt2020_pq_10bit(&rgb, 3, 2, mode);
            for (pixel, &y) in rgb.as_chunks::<3>().0.iter().zip(&hdr.y) {
                let [r, g, b] = pixel.map(f16_to_f32);
                let [pr, pg, pb] = scrgb_to_bt2020_linear(r, g, b).map(scrgb_linear_to_pq);
                assert_eq!(y, bt2020_rgb_to_ycbcr_10bit_full(pr, pg, pb).0);
            }
        }
    }

    #[test]
    fn odd_dimensions_convert_cleanly_in_420_and_444() {
        // 3x3 scRGB 100-nit neutral gray (1.25 in f16 = 0x3d00)
        let f16_125: u16 = 0x3d00;
        let rgb16f = vec![f16_125; 3 * 3 * 3];

        let p420 = convert_scrgb16f_to_bt2020_pq_10bit(&rgb16f, 3, 3, ChromaSubsampling::Cs420);
        assert_eq!(p420.y.len(), 9);
        assert_eq!(p420.chroma_width, 2);
        assert_eq!(p420.chroma_height, 2);
        assert_eq!(p420.cb.len(), 4);
        // ~0.50808 * 1023 ≈ 520
        assert!((p420.y[0] as i32 - 520).abs() <= 1);
        assert_eq!(p420.cb[0], 512);
        assert_eq!(p420.cr[0], 512);

        let bgr = vec![200u8; 3 * 3 * 3];
        let sdr444 = convert_bgr8_srgb_to_bt709_8bit(&bgr, 3, 3, ChromaSubsampling::Cs444);
        assert_eq!(sdr444.y.len(), 9);
        assert_eq!(sdr444.cb.len(), 9);
        assert_eq!(sdr444.y[0], 200);
        assert_eq!(sdr444.cb[0], 128);
        assert_eq!(sdr444.cr[0], 128);
    }
}
