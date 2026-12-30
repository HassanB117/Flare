//! HDR signalling for completed OBS fragmented MP4 files. No work per frame.
//! AMF can return an early, untagged sequence header to the muxer even though
//! every keyframe contains the complete PQ header. Some readers initialize
//! their color pipeline from av1C before they see the first frame.
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

const PQ: &[u8] = b"colrnclx\x00\x09\x00\x10\x00\x09";
const PREFIX: usize = 64 * 1024;

/// Flare stores nclx inside the leading moov (MP4) or meta (AVIF).
pub async fn is_pq(path: &Path) -> bool {
    if !path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("avif"))
    {
        return false;
    }
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| f.take(PREFIX as u64).read_to_end(&mut bytes))
            .is_ok()
            && bytes.windows(PQ.len()).any(|s| s == PQ)
    })
    .await
    .unwrap_or(false)
}

fn u32be(data: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(..4)?.try_into().ok()?))
}

// Walk direct children only. Unsupported large boxes, incomplete boxes and
// nonstandard layouts are deliberately left alone.
fn child<'a>(mut data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    loop {
        let size = u32be(data)? as usize;
        let body = data.get(8..size)?;
        if data.get(4..8)? == name {
            return Some(body);
        }
        data = data.get(size..)?;
    }
}

fn bits(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |shift| (byte >> shift) & 1))
        .collect()
}

/// Match the two AMF sequence headers bit-for-bit except for the added
/// timing_info and color_description fields. Main, 10-bit, 4:2:0, limited.
/// See AV1 sections 5.5.1 and 5.5.2, and AV1-ISOBMFF section 2.3.4.
fn matching_headers(config: &[u8], sample: &[u8]) -> bool {
    let valid = |h: &[u8]| {
        (12..=64).contains(&h.len())
            && h[0] == 0x0a
            && h[1] == (0x80 | (h.len() - 3) as u8)
            && h[2] == 0
    };
    if !valid(config) || !valid(sample) || sample.len() != config.len() + 12 {
        return false;
    }
    let a = bits(&config[3..]);
    let b = bits(&sample[3..]);
    let Some(end) = a.iter().rposition(|&v| v == 1) else {
        return false;
    };
    // The final bits in a are high_bitdepth, monochrome, color description,
    // range, chroma position, separate UV delta, film grain and trailing one.
    if end < 60 || a[..6] != [0; 6] || a[end - 8..=end] != [1, 0, 0, 0, 0, 0, 0, 0, 1] {
        return false;
    }
    let flag = end - 6;
    let tagged = flag + 67;
    b[..6] == [0, 0, 0, 0, 0, 1]
        && b[6..38] == bits(&1u32.to_be_bytes())
        && b[38..70].contains(&1)
        && b[70..73] == [1, 1, 0]
        && a[6..flag] == b[73..tagged]
        && b[tagged] == 1
        && b[tagged + 1..tagged + 25] == bits(&[9, 16, 9])
        && b[tagged + 25..=end + 91] == a[flag + 1..=end]
        && b[end + 92..].iter().all(|&v| v == 0)
}

fn replacement(prefix: &[u8], file_size: u64) -> Option<(usize, Vec<u8>)> {
    let moov = child(prefix, b"moov")?;
    let track = child(moov, b"trak")?;
    let tkhd = child(track, b"tkhd")?;
    if tkhd.first() != Some(&0) {
        return None;
    }
    let id = tkhd.get(12..16)?;
    let media = child(track, b"mdia")?;
    let table = child(child(media, b"minf")?, b"stbl")?;
    let entries = child(table, b"stsd")?;
    if u32be(entries.get(4..)?)? != 1 {
        return None;
    }
    let visual = child(entries.get(8..)?, b"av01")?.get(78..)?;
    let config = child(visual, b"av1C")?;
    let color = child(visual, b"colr")?;
    let clli = child(visual, b"clli")?;
    let mastering = child(visual, b"mdcv")?;
    // Only reclaim OBS's synthetic 1000/1000 light levels, never measured
    // metadata. The real sequence header needs exactly those extra 12 bytes.
    if !matches!(config.get(..4)?, [0x81, 0..=31, 0x4c, 0])
        || color != b"nclx\x00\x09\x00\x10\x00\x09\x00"
        || clli != [3, 232, 3, 232]
        || u32be(mastering.get(16..)?)? != 10_000_000
    {
        return None;
    }
    let offset = |s: &[u8]| s.as_ptr() as usize - prefix.as_ptr() as usize;
    if offset(color) != offset(config) + config.len() + 8
        || offset(clli) != offset(color) + color.len() + 8
    {
        return None;
    }

    // Require the first video run to start at the very first byte of mdat.
    let moof = child(prefix, b"moof")?;
    let traf = child(moof, b"traf")?;
    let tfhd = child(traf, b"tfhd")?;
    let trun = child(traf, b"trun")?;
    let base = offset(moof) - 8;
    let mdat = offset(moof) + moof.len();
    if tfhd.get(4..8)? != id
        || u32be(tfhd)? & 1 == 0
        || tfhd.get(8..16)? != (base as u64).to_be_bytes()
        || u32be(trun)? & 1 == 0
        || u32be(trun.get(4..)?)? == 0
        || base + u32be(trun.get(8..)?)? as usize != mdat + 8
        || prefix.get(mdat + 4..mdat + 8)? != b"mdat"
    {
        return None;
    }
    let size = u32be(prefix.get(mdat..)?)? as u64;
    let old = config.get(4..)?;
    let len = old.len() + 12;
    if size < (8 + len) as u64 || mdat as u64 + size > file_size {
        return None;
    }
    let sample = prefix.get(mdat + 8..mdat + 8 + len)?;
    if !matching_headers(old, sample) {
        return None;
    }
    let mut out = ((12 + len) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(b"av1C");
    out.extend_from_slice(&config[..4]);
    out.extend_from_slice(sample);
    out.extend_from_slice(&prefix[offset(color) - 8..offset(color) + color.len()]);
    let start = offset(config) - 8;
    (start + out.len() == offset(clli) + clli.len()).then_some((start, out))
}

/// Run once, on the organizer's blocking worker, before exposing a new clip.
/// Keep the header footprint, every sample and all fragment offsets intact.
pub fn finalize(path: &Path) -> io::Result<bool> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(windows::Win32::Storage::FileSystem::FILE_SHARE_READ.0)
        .open(path)?;
    let len = file.metadata()?.len();
    let mut prefix = vec![0; len.min(PREFIX as u64) as usize];
    file.read_exact(&mut prefix)?;
    let Some((start, updated)) = replacement(&prefix, len) else {
        return Ok(false);
    };
    file.seek(SeekFrom::Start(start as u64))?;
    if let Err(err) = file.write_all(&updated) {
        file.seek(SeekFrom::Start(start as u64))?;
        file.write_all(&prefix[start..start + updated.len()])?;
        return Err(err);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    // AMF sequence headers for 2560x1440, 60 fps, 10-bit AV1.
    const EARLY: &[u8] = &[
        0x0a, 0x8c, 0, 0, 0, 0, 0x62, 0xea, 0x7f, 0xec, 0xff, 0x40, 9, 0xf5, 1,
    ];
    const FRAME: &[u8] = &[
        0x0a, 0x98, 0, 4, 0, 0, 0, 4, 0, 0, 0, 0xf3, 0, 0, 0x0c, 0x5d, 0x4f, 0xfd, 0x9f, 0xe8, 1,
        0x3e, 0xa8, 0x48, 0x80, 0x48, 0x20,
    ];

    #[test]
    fn matches_only_equivalent_pq_headers() {
        assert!(matching_headers(EARLY, FRAME));
        for index in [0, 1, 3, 14, 18, 22, 23, 24, 25, 26] {
            let mut changed = FRAME.to_vec();
            changed[index] ^= 1;
            assert!(!matching_headers(EARLY, &changed));
        }
        for len in 0..FRAME.len() {
            assert!(!matching_headers(EARLY, &FRAME[..len]));
        }
    }

    #[test]
    fn ignores_invalid_boxes_and_non_mp4_data() {
        for bytes in [
            b"".as_slice(),
            b"\0\0\0\0moov",
            b"\0\0\0\x04moov",
            b"\xff\xff\xff\xffmoov",
            FRAME,
        ] {
            assert!(replacement(bytes, bytes.len() as u64).is_none());
        }
    }

    #[tokio::test]
    #[ignore = "Set FLARE_TEST_HDR_CLIP to an OBS AMF fragmented HDR MP4. Writes only a new test copy."]
    async fn verify_hdr_clip() -> anyhow::Result<()> {
        let src = std::path::PathBuf::from(std::env::var_os("FLARE_TEST_HDR_CLIP").unwrap());
        let root = tempfile::Builder::new()
            .prefix("hdr-compare-")
            .tempdir_in("target")?;
        let path = root.path().join("Flare-HDR.mp4");
        std::fs::copy(&src, &path)?;
        assert!(is_pq(&path).await);
        assert!(finalize(&path)?);
        assert!(!finalize(&path)?);
        let mut a = std::fs::File::open(&src)?;
        let mut b = std::fs::File::open(&path)?;
        let mut prefix = vec![0; PREFIX];
        a.read_exact(&mut prefix)?;
        let (off, bytes) = replacement(&prefix, a.metadata()?.len()).unwrap();
        prefix[off..off + bytes.len()].copy_from_slice(&bytes);
        let mut patched = vec![0; PREFIX];
        b.read_exact(&mut patched)?;
        assert_eq!(prefix, patched);
        assert_eq!(a.metadata()?.len(), b.metadata()?.len());
        loop {
            let n = a.read(&mut prefix)?;
            if n == 0 {
                break;
            }
            b.read_exact(&mut patched[..n])?;
            assert_eq!(prefix[..n], patched[..n]);
        }
        println!("Verified copy {}", root.keep().display());
        Ok(())
    }
}
