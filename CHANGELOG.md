# Flare v1.2.0 — Changelog

Flare now supports **up to 120 FPS** for recordings and instant replays, with a new Health tab to help you compare capture settings.

### Upgrading from v1.1.0

1. Save any replay you want to keep, finish recording and exit Flare and OBS.
2. Extract the Windows x64 ZIP and run **flare.exe**. Let Flare start OBS once to migrate the dedicated FlareCapture profile.
3. Review **Settings → Video & replay**. Previous file-size and bitrate settings migrate to **Ultra (CQP 16)**. File sizes now vary with motion and may be substantially larger. Existing clips are unchanged.

### Recording and replay

- Choose 30, 60, 90 or 120 FPS. The default stays at 60 FPS. Higher frame rates can increase GPU load and storage use.
- Choose a quality preset or set a custom CQP value. AMD users can also choose between Quality and Balanced encoder presets.
- Replay memory limits now account for frame rate, quality, duration and installed RAM. Busy scenes and keyframe alignment can shorten saved clips.
- Video setting changes wait for active recordings and pending saves. Changing quality, frame rate, encoder preset or duration clears unsaved replay history when the active buffer restarts. A paused buffer stays paused.

### Capture sources and diagnostics

- Windows Graphics Capture remains the default. Desktop Duplication (DXGI) and Game Capture with automatic display fallback are available on the next engine start.
- **Game Capture can show your desktop** when a fullscreen game is unavailable or capture is lost.
- The new **Health** tab shows OBS FPS, render time, skipped frames, encoder details and memory usage. Set a baseline to compare settings. Check game FPS and frame times separately.

### HDR and compatibility

- Improved HDR playback compatibility for new AMD AV1 recordings and replays by repairing incomplete MP4 configuration headers when detected.
- Library thumbnails and save previews use consistent HDR tone mapping when FFmpeg with zscale is available.
- Simplified OBS profile updates and removed unused dependencies. The Windows x64 package includes the native libaom screenshot encoder.

### Validation

Simultaneous recording and replay at 2560 × 1440, 120 FPS, 10-bit HDR and CQP 16 passed an isolated OBS test on an AMD Radeon RX 9060 XT using synthetic motion. Gaming performance depends on your hardware, game and settings.

---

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
