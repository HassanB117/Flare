# Flare v1.1.0 — Changelog

### 🖥️ Dashboard

- The dashboard now opens at 520 × 860 instead of 1000 × 576. Library, Hotkeys and Settings adapt as you resize between portrait and landscape.
- Screenshot settings show only the options for your selected encoding mode, including the new True Lossless mode.
- The capture library now recognizes OpenEXR screenshots.

### 📸 Screenshot performance

- HDR color conversion ran approximately **3.7× faster** in benchmarks. Synthetic 4K HDR encoder benchmarks showed approximately **8.3% lower peak memory use**.
- Removing unused alpha data cut raw screenshot buffer memory by **25%**. Flare also briefly reuses the Direct3D 11 device between captures.
- The shutter responds immediately while screenshots save in the background. Separating frame acquisition from encoding keeps consecutive captures responsive. Up to two captures can be in progress at once.
- AVIF quality retries reuse the prepared frame. Full resolution, 10-bit HDR and 4:4:4 chroma remain available.

### ⚡ Hardware acceleration and encoding

- Experimental Direct3D 11 acceleration handles HDR and SDR color conversion and preview generation. Flare falls back to the CPU if GPU conversion fails.
- The Windows release bundles **libaom**. Enable **Fast AVIF encoding** to use it without starting FFmpeg. If encoding fails, Flare tries FFmpeg when available, then the built-in rav1e encoder.
- Improved AVIF size estimates reduce encoding attempts. Encoder thread limits help leave CPU time available for games.

### 💎 True Lossless screenshots

- Choose **Settings → Screenshots → True Lossless** for SDR PNG or HDR OpenEXR with 16-bit floating-point channels.
- Native capture preserves the captured RGB values without color conversion, quantization or chroma subsampling. HDR capture no longer silently falls back to SDR in this mode.
- True Lossless applies no file-size cap or automatic quality reduction and keeps original OBS PNG files regardless of size. Switching back restores your AVIF preferences.
- Independent decoding of 4K HDR and SDR test images verified pixel-perfect output.

### 🎥 Video quality

- Flare automatically switches OBS between 10-bit HDR (Rec. 2100 PQ) and SDR (Rec. 709). The dashboard shows the active video color mode.
- Mode changes wait for active recordings and replay saves to finish. Flare preserves your bitrate and file-size preferences.
- Added B-frame support for more efficient AMD AV1 compression.

### 🛠️ Stability and diagnostics

- Improved resource use and queue handling during rapid captures. Logs now break down capture, conversion, encoding and save times.
- Accepted screenshots finish saving before Flare exits. Pending encoding no longer unnecessarily delays OBS recording shutdown.
- Improved protection against incomplete files and accidental overwrites.
- Flare avoids restarting independent OBS sessions and preserves a paused replay buffer during HDR transitions.
- Expanded automated coverage for screenshot quality, memory management, encoding and failure recovery.

### ⚠️ Known limitations

- Switching HDR modes clears unsaved replay history. Save any replay you want to keep before switching.
- Flare skips new screenshot requests while both capture slots are occupied.
- Heavy system load can affect screenshot performance. Experimental GPU conversion speed depends on GPU workload. The latest optimizations still need live Windows gaming validation.
- True Lossless files can be much larger than AVIF files. HDR OpenEXR screenshots require a compatible viewer.
