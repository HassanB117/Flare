//! Optional local FFmpeg/libaom still encoding. Only uncompressed YUV and AV1
//! packets cross the pipes. Flare owns the AVIF metadata and final byte check.

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use bytemuck::Pod;
use tracing::warn;

use super::encode::EncodedScreenshot;
use crate::backend::ffmpeg_path;
use crate::config::{ChromaSubsampling, ScreenshotConfig};

struct Frame<'a, T> {
    width: usize,
    height: usize,
    planes: [&'a [T]; 3],
}

impl<T: Pod> Frame<'_, T> {
    fn packet(
        &self,
        exe: &Path,
        cfg: &ScreenshotConfig,
        crf: u8,
        all_intra: bool,
    ) -> Result<Vec<u8>> {
        let hdr = size_of::<T>() == 2;
        let format = match (cfg.chroma_subsampling, hdr) {
            (ChromaSubsampling::Cs444, true) => "yuv444p10le",
            (ChromaSubsampling::Cs444, false) => "yuv444p",
            (ChromaSubsampling::Cs420, true) => "yuv420p10le",
            (ChromaSubsampling::Cs420, false) => "yuv420p",
        };
        let (primaries, transfer, matrix) = if hdr {
            ("bt2020", "smpte2084", "bt2020nc")
        } else {
            ("bt709", "iec61966-2-1", "bt709")
        };
        let tiles = match (self.width, self.height) {
            (2048.., 1024..) => "4x4",
            (1024.., 512..) => "2x2",
            _ => "1x1",
        };
        // CRF 0 is lossless in the supplied planes, even at the fastest preset.
        let speed = if crf == 0 {
            8
        } else {
            cfg.speed.clamp(1, 7) + 1
        };
        // Below-normal priority can starve the encoder in CPU-bound games. Limit
        // parallelism on the fast path instead so the game has CPU time too.
        let threads = super::screenshot_workers();
        let mut command = Command::new(exe);
        command
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .args([
                "-v",
                "error",
                "-nostdin",
                "-filter_threads",
                "1",
                "-threads",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                format,
            ])
            .args(["-s", &format!("{}x{}", self.width, self.height)])
            // Set input color properties before -i to prevent range conversion.
            .args([
                "-color_range",
                "pc",
                "-color_primaries",
                primaries,
                "-color_trc",
                transfer,
                "-colorspace",
                matrix,
            ])
            .args(["-i", "pipe:0", "-frames:v", "1", "-c:v", "libaom-av1"])
            // Reject implicit bit-depth or chroma conversion on older builds.
            .args(["-pix_fmt", &format!("+{format}"), "-still-picture", "1"])
            .args(["-b:v", "0", "-row-mt", "1", "-tiles", tiles]);
        if all_intra {
            command.args(["-usage", "allintra"]);
        }
        let mut child = command
            .args([
                "-cpu-used",
                &speed.to_string(),
                "-crf",
                &crf.to_string(),
                "-threads",
                &threads.to_string(),
                "-f",
                "obu",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting FFmpeg")?;
        let mut stdin = child.stdin.take().context("missing FFmpeg input pipe")?;
        let write = self
            .planes
            .iter()
            .try_for_each(|plane| stdin.write_all(bytemuck::cast_slice(plane)));
        drop(stdin);
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "FFmpeg error: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        write?;
        ensure!(
            payload(&output.stdout).first() == Some(&0x0a),
            "missing AV1 sequence header"
        );
        Ok(output.stdout)
    }

    /// A montage of unscaled tiles estimates the rate of a detailed full frame.
    /// The estimate only chooses a starting point. Never save the montage.
    fn estimate(&self, exe: &Path, cfg: &ScreenshotConfig, mut low: u8) -> Result<u8> {
        const TILE: usize = 128;
        const COLS: usize = 4;
        const ROWS: usize = 3;
        let mut high = 63;
        if self.width < 1024 || self.height < 768 {
            return Ok((low + high) / 2);
        }
        let samples: [Vec<T>; 3] = std::array::from_fn(|index| {
            let scale = if index != 0 && cfg.chroma_subsampling == ChromaSubsampling::Cs420 {
                2
            } else {
                1
            };
            let stride = self.width.div_ceil(scale);
            let tile = TILE / scale;
            let mut plane = Vec::with_capacity(COLS * ROWS * tile * tile);
            for row in 0..ROWS {
                let y = ((2 * row + 1) * self.height / (2 * ROWS) - TILE / 2) / scale;
                for dy in 0..tile {
                    for col in 0..COLS {
                        let x = ((2 * col + 1) * self.width / (2 * COLS) - TILE / 2) / scale;
                        let pos = (y + dy) * stride + x;
                        plane.extend_from_slice(&self.planes[index][pos..pos + tile]);
                    }
                }
            }
            plane
        });
        let preview = Frame {
            width: COLS * TILE,
            height: ROWS * TILE,
            planes: samples.each_ref().map(Vec::as_slice),
        };
        let budget = (cfg.size_limit_bytes() as u64 * (preview.width * preview.height) as u64
            / (self.width * self.height) as u64) as usize;
        while low < high {
            let mid = (low + high) / 2;
            if payload(&preview.packet(exe, cfg, mid, false)?).len() < budget {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        Ok(low)
    }
}

// Skip the temporal delimiter without shifting the entire AV1 packet.
fn payload(packet: &[u8]) -> &[u8] {
    packet.strip_prefix(&[0x12, 0x00]).unwrap_or(packet)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Settings {
    width: usize,
    height: usize,
    hdr: bool,
    chroma: ChromaSubsampling,
    speed: u8,
    first: u8,
    limit: usize,
}

// Only retain numbers. The first full frame is always encoded at the user's
// ceiling. Its size is a cheap check for a scene change before reusing a hint.
#[derive(Clone, Copy)]
struct Hint {
    settings: Settings,
    first_bytes: usize,
    crf: u8,
}

impl Hint {
    fn matches(self, settings: Settings, first_bytes: usize) -> bool {
        self.settings == settings && self.first_bytes.abs_diff(first_bytes) <= first_bytes / 20
    }
}

fn quality_to_crf(quality: u8) -> u8 {
    ((100 - quality.clamp(1, 100)) as u16 * 63).div_ceil(99) as u8
}

fn candidate(
    packet: &[u8],
    limit: usize,
    wrap: impl FnOnce(&[u8]) -> Result<Vec<u8>>,
) -> Result<Option<Vec<u8>>> {
    let obu = payload(packet);
    // The container can only add bytes. Avoid a second large allocation when
    // the packet already exceeds the cap, then check the actual AVIF as well.
    if obu.len() >= limit {
        return Ok(None);
    }
    let bytes = wrap(obu)?;
    Ok((bytes.len() < limit).then_some(bytes))
}

pub(super) fn try_encode<T: Pod>(
    cfg: &ScreenshotConfig,
    width: usize,
    height: usize,
    planes: [&[T]; 3],
    wrap: impl Fn(&[u8]) -> Result<Vec<u8>>,
) -> Option<Result<EncodedScreenshot>> {
    if !cfg.prefer_libaom {
        return None;
    }
    let exe = ffmpeg_path()?;
    let frame = Frame {
        width,
        height,
        planes,
    };
    let first = quality_to_crf(cfg.quality);
    let limit = cfg.size_limit_bytes();
    // All-intra trades compression efficiency for speed, with identical decoded
    // planes at CRF 0. Retry the denser lossless mode before lowering quality
    // if the file is too large, or if FFmpeg lacks all-intra support.
    if first == 0
        && let Ok(Some(bytes)) = frame
            .packet(&exe, cfg, 0, true)
            .and_then(|packet| candidate(&packet, limit, &wrap))
    {
        return Some(Ok(EncodedScreenshot {
            encoder: "libaom-allintra",
            bytes,
            quality: 100,
            attempts: 1,
        }));
    }
    static LAST: Mutex<Option<Hint>> = Mutex::new(None);
    let settings = Settings {
        width,
        height,
        hdr: size_of::<T>() == 2,
        chroma: cfg.chroma_subsampling,
        speed: cfg.speed,
        first,
        limit,
    };
    let first_bytes = std::cell::Cell::new(0);
    let search = search_crf(
        first,
        |crf| {
            let packet = frame.packet(&exe, cfg, crf, false)?;
            if crf == first {
                first_bytes.set(packet.len());
            }
            candidate(&packet, limit, &wrap)
        },
        |low| {
            let last = *LAST.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hint) = last.filter(|h| h.matches(settings, first_bytes.get())) {
                tracing::debug!(crf = hint.crf, "Reused AVIF size estimate");
                Ok(hint.crf)
            } else {
                frame.estimate(&exe, cfg, low)
            }
        },
    );
    match search {
        Ok(Some(mut encoded)) => {
            if encoded.attempts > 1 {
                *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Hint {
                    settings,
                    first_bytes: first_bytes.get(),
                    crf: quality_to_crf(encoded.quality),
                });
            }
            encoded.attempts += u8::from(first == 0);
            Some(Ok(encoded))
        }
        Ok(None) => Some(Err(anyhow::anyhow!(
            "No screenshot saved. Increase the {} MB limit to keep full resolution.",
            cfg.max_size_mb
        ))),
        Err(err) => {
            warn!(error = %err, "FFmpeg unavailable, retrying with rav1e");
            None
        }
    }
}

fn search_crf(
    first: u8,
    mut encode: impl FnMut(u8) -> Result<Option<Vec<u8>>>,
    estimate: impl FnOnce(u8) -> Result<u8>,
) -> Result<Option<EncodedScreenshot>> {
    let mut low = first;
    let mut high = 63;
    let mut crf = first;
    let mut best = None;
    let mut attempts = 0;
    let mut estimate = Some(estimate);
    while low <= high {
        attempts += 1;
        let bytes = encode(crf)?;
        let fits = bytes.is_some();
        if let Some(bytes) = bytes {
            best = Some(EncodedScreenshot {
                encoder: "libaom",
                bytes,
                quality: 100 - (u16::from(crf) * 99 / 63) as u8,
                attempts,
            });
            if crf == first {
                break;
            }
            high = crf - 1;
        } else {
            low = crf + 1;
        }
        if low > high {
            break;
        }
        crf = if let Some(predict) = estimate.take() {
            predict(low)?.clamp(low, high)
        } else if attempts == 2 {
            // Test the neighboring quality before falling back to binary search.
            if fits { high } else { low }
        } else {
            (low + high) / 2
        };
    }
    if let Some(result) = &mut best {
        result.attempts = attempts;
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_packets_skip_wrapping_and_container_counts_toward_limit() {
        assert!(
            candidate(&[1; 10], 10, |_| panic!("oversized packet"))
                .unwrap()
                .is_none()
        );
        let packet = [0x12, 0, 0x0a, 1, 2];
        let wrap = |obu: &[u8]| {
            assert_eq!(obu, &[0x0a, 1, 2]);
            Ok(vec![1; 5])
        };
        assert!(candidate(&packet, 5, wrap).unwrap().is_none());
        assert_eq!(candidate(&packet, 6, wrap).unwrap(), Some(vec![1; 5]));
    }

    #[test]
    fn hints_require_similar_size_and_matching_settings() {
        let settings = Settings {
            width: 3840,
            height: 2160,
            hdr: true,
            chroma: ChromaSubsampling::Cs444,
            speed: 4,
            first: 0,
            limit: 8_000_000,
        };
        let hint = Hint {
            settings,
            first_bytes: 1000,
            crf: 10,
        };
        assert!(hint.matches(settings, 1010));
        assert!(!hint.matches(settings, 1200));
        assert!(!hint.matches(
            Settings {
                hdr: false,
                ..settings
            },
            1000
        ));
        assert!(!hint.matches(
            Settings {
                limit: 1_000_000,
                ..settings
            },
            1000
        ));
        for crf in 0..=63 {
            assert_eq!(quality_to_crf(100 - (u16::from(crf) * 99 / 63) as u8), crf);
        }
    }

    #[test]
    fn first_fit_skips_sampling_and_respects_ceiling() {
        let result = search_crf(
            12,
            |crf| {
                assert_eq!(crf, 12);
                Ok(Some(vec![0; 100]))
            },
            |_| panic!("tried to estimate a frame that already fits"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.attempts, 1);
    }

    #[test]
    fn estimate_cannot_bypass_size_check_or_lower_quality_unnecessarily() {
        for guess in [1, 20, 39, 54, 63] {
            for threshold in 1..=64 {
                let mut tried = Vec::new();
                let result = search_crf(
                    0,
                    |crf| {
                        assert!(!tried.contains(&crf));
                        tried.push(crf);
                        Ok((crf >= threshold).then(|| vec![crf; 99]))
                    },
                    |_| Ok(guess),
                )
                .unwrap();
                if threshold == 64 {
                    assert!(result.is_none());
                } else {
                    let encoded = result.unwrap();
                    assert_eq!(encoded.bytes, vec![threshold; 99]);
                    assert_eq!(encoded.attempts as usize, tried.len());
                }
            }
        }
    }
}
