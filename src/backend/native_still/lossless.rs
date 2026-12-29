//! Write the original Windows RGB samples directly. No YUV conversion,
//! tone mapping, chroma subsampling, or file-size search.
use std::fs;
use std::io::{BufWriter, Seek, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use exr::prelude::{
    Compression, Encoding, Image, Layer, LayerAttributes, SpecificChannels, Vec2, WritableImage,
    attribute::Chromaticities, f16,
};

use super::{CapturedFrame, CapturedPixels, NativeStillResult};

pub(super) fn extension(frame: &CapturedFrame) -> Result<&'static str> {
    match frame.pixels {
        CapturedPixels::Bgr8Srgb(_) => Ok("png"),
        CapturedPixels::Rgb16Float(_) => Ok("exr"),
        _ => bail!("True Lossless requires the original RGB frame"),
    }
}

pub(super) fn save(frame: CapturedFrame, path: &Path) -> Result<NativeStillResult> {
    let ext = extension(&frame)?;
    ensure!(
        path.extension().is_some_and(|e| e == ext),
        "Expected a .{ext} filename"
    );
    let CapturedFrame {
        width,
        height,
        pixels,
    } = frame;
    let samples = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .filter(|&n| n > 0)
        .context("Invalid screenshot dimensions")?;

    let dir = path.parent().context("Missing screenshot folder")?;
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    let mut writer = BufWriter::with_capacity(128 * 1024, temp.as_file_mut());
    match pixels {
        CapturedPixels::Bgr8Srgb(mut bgr) => {
            ensure!(bgr.len() == samples, "Incomplete SDR screenshot");
            write_png(&mut writer, width, height, &mut bgr)?;
        }
        CapturedPixels::Rgb16Float(rgb) => {
            ensure!(rgb.len() == samples, "Incomplete HDR screenshot");
            write_exr(&mut writer, width as usize, height as usize, &rgb)?;
        }
        _ => unreachable!("extension rejects converted frames"),
    }
    writer.flush()?;
    drop(writer);
    let bytes_written = temp.as_file().metadata()?.len() as usize;
    temp.persist_noclobber(path)
        .with_context(|| format!("Failed to save {}", path.display()))?;
    Ok(NativeStillResult {
        path: path.to_owned(),
        width,
        height,
        is_hdr: ext == "exr",
        bytes_written,
    })
}

fn write_png(out: impl Write, width: u32, height: u32, bgr: &mut [u8]) -> Result<()> {
    let mut encoder = png::Encoder::new(out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    let mut stream = writer.stream_writer()?;
    for row in bgr.chunks_exact_mut(width as usize * 3) {
        for pixel in row.as_chunks_mut::<3>().0 {
            pixel.swap(0, 2);
        }
        stream.write_all(row)?;
    }
    stream.finish()?;
    writer.finish()?;
    Ok(())
}

fn write_exr(out: impl Write + Seek, width: usize, height: usize, rgb: &[u16]) -> Result<()> {
    // Reinterpret the captured half floats without rounding through f32.
    let channels = SpecificChannels::rgb(|pos: Vec2<usize>| {
        let i = (pos.y() * width + pos.x()) * 3;
        (
            f16::from_bits(rgb[i]),
            f16::from_bits(rgb[i + 1]),
            f16::from_bits(rgb[i + 2]),
        )
    });
    // Windows scRGB uses linear Rec.709 primaries, D65 and 80 cd/m² at 1.0.
    let attributes = LayerAttributes {
        white_luminance: Some(80.0),
        ..Default::default()
    };
    let encoding = Encoding {
        compression: Compression::RLE,
        ..Encoding::UNCOMPRESSED
    };
    let mut image = Image::from_layer(Layer::new((width, height), attributes, encoding, channels));
    image.attributes.chromaticities = Some(Chromaticities {
        red: Vec2(0.64, 0.33),
        green: Vec2(0.30, 0.60),
        blue: Vec2(0.15, 0.06),
        white: Vec2(0.3127, 0.3290),
    });
    image.write().non_parallel().to_buffered(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_roundtrips_every_channel_and_row() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("shot.png");
        let (width, height) = (257, 37);
        let bgr: Vec<_> = (0..width * height * 3)
            .map(|i| (i * 13 + i / 7) as u8)
            .collect();
        let frame = CapturedFrame {
            width,
            height,
            pixels: CapturedPixels::Bgr8Srgb(bgr.clone()),
        };
        let saved = save(frame, &path)?;
        assert!(!saved.is_hdr);
        assert_eq!(saved.bytes_written as u64, fs::metadata(&path)?.len());
        let decoded = image::open(&path)?.into_rgb8();
        assert_eq!(decoded.dimensions(), (width, height));
        for (pixel, original) in decoded.pixels().zip(bgr.as_chunks::<3>().0) {
            assert_eq!(pixel.0, [original[2], original[1], original[0]]);
        }
        Ok(())
    }

    #[test]
    fn exr_preserves_all_half_float_bit_patterns_and_scrgb_metadata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("shot.exr");
        let (width, height) = (257, 257);
        let rgb: Vec<_> = (0..width * height * 3).map(|i| i as u16).collect();
        let frame = CapturedFrame {
            width,
            height,
            pixels: CapturedPixels::Rgb16Float(rgb.clone()),
        };
        let saved = save(frame, &path)?;
        assert!(saved.is_hdr);
        let decoded = exr::prelude::read_first_rgba_layer_from_file(
            &path,
            |size, _| vec![0u16; size.area() * 3],
            move |data, pos, (r, g, b, _): (f16, f16, f16, f16)| {
                let i = (pos.y() * width as usize + pos.x()) * 3;
                data[i..i + 3].copy_from_slice(&[r.to_bits(), g.to_bits(), b.to_bits()]);
            },
        )?;
        assert_eq!(
            decoded.layer_data.size,
            Vec2(width as usize, height as usize)
        );
        assert_eq!(decoded.layer_data.attributes.white_luminance, Some(80.0));
        assert_eq!(
            decoded.attributes.chromaticities.unwrap().white,
            Vec2(0.3127, 0.3290)
        );
        assert!(decoded.layer_data.channel_data.pixels == rgb);
        Ok(())
    }

    #[test]
    fn errors_leave_no_partial_file_and_never_replace_a_capture() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("shot.png");
        let frame = |data| CapturedFrame {
            width: 1,
            height: 1,
            pixels: CapturedPixels::Bgr8Srgb(data),
        };
        assert!(save(frame(vec![1, 2]), &path).is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        fs::write(&path, b"existing")?;
        assert!(save(frame(vec![1, 2, 3]), &path).is_err());
        assert_eq!(fs::read(&path)?, b"existing");
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}
