# Flare

Flare is a Windows 11 tray app for taking HDR screenshots, saving instant replays, and recording games with OBS Studio. It files captures by game and shows a small preview when each save completes.

**[Latest Windows release](https://github.com/HassanB117/Flare/releases/latest)** · [Changelog](CHANGELOG.md) · [Report an issue](https://github.com/HassanB117/Flare/issues/new)

The original v1.0.0 ZIP was withdrawn after Microsoft Defender detections. Leave flagged files in quarantine. The revised package has `-r2` in its filename and a new SHA-256 checksum.

## Getting started

1. Install [OBS Studio](https://obsproject.com/download) for replays and recordings. Close OBS before the initial Flare setup so it can configure OBS WebSocket.
2. Extract the Windows x64 ZIP from the latest release and run `flare.exe`. Flare runs in the Windows notification area.
3. Review the detected settings and select **Set up OBS** to create the dedicated `FlareCapture` profile and scene collection. Left-click the flame in the tray to open the dashboard. Right-click to take a screenshot, save a replay, start or stop recording, pause or resume the replay buffer, or switch the engine between standby and active.

Flare targets 64-bit Windows 11. Native screenshots also work when OBS is offline. FFmpeg on `PATH` enables video thumbnails and, when it includes libaom, fast AVIF encoding. Builds with the optional `native-aom` feature can use libaom directly without FFmpeg.

## Dashboard

- **Home** shows capture status, replay and recording controls, video settings and the output folder. The ring shows the configured replay length, then elapsed time during a Flare recording.
- **Library** loads when opened. Search by filename or game, filter by media type and switch between grid and list views. Select a thumbnail to open it in the default Windows app. Use the three-dot menu to reveal or delete a file.
- **Hotkeys** manages keyboard shortcuts and Xbox Share controls.
- **Settings** groups storage, video and replay, screenshots and engine behavior.

The tray flame turns orange when replay is ready and red while recording. Gray means the replay buffer is inactive. Hover over the icon for the current status.

Flare shows temporary, click-through capture previews and status alerts on the active monitor. They don't appear in Windows Notification Center. Toggle desktop notifications under **Settings → General**.

Under **Settings → Sound**, choose **Minimal** (default), **Mechanical** or **Digital**. Adjust the volume, preview each sound or mute individual cues for screenshots, replays, recording start, recording saved and errors. The sound packs are built into Flare.

**Set up OBS** installs the audio plugin automatically so you can hear cues without recording them. Setup reuses a compatible installation or verifies the downloaded ZIP and both plugin DLLs against pinned SHA-256 checksums. Setup runs with your existing permissions. If Windows restricts access to the shared OBS plugins folder, use the [official plugin installer](https://github.com/Ayrton09/win-capture-audio/releases/tag/2.4.0) and retry setup. Restart OBS if it was open during installation.

Flare checks the local **FlareCapture** profile and collection before starting the replay buffer. It uses a single OBS mix that excludes Flare's process tree for both recording and replay. This process-based mix can include apps playing on other output devices. To avoid duplicate audio, leave the original **Desktop Audio** input muted while the filtered source is active. If Flare cannot verify isolation, it suspends notification sounds and previews for the session. **Settings → Sound** shows the current state. A microphone can still pick up sounds from speakers.

## Capture controls

| Action | Default hotkey |
| --- | --- |
| Take a screenshot | `Ctrl+Shift+F11` |
| Save the current replay | `Ctrl+Shift+F10` |
| Start or stop recording | `Ctrl+Shift+F9` |

Change shortcuts in the dashboard. Tap the controller's Share button for a screenshot or hold it for a replay. If Windows captures twice, you can opt into **Override Xbox Game Bar** in **Hotkeys**. Restart Game Bar if needed for the changes to take effect.

Captures go to `%USERPROFILE%\Videos\Flare` by default. Under **Settings → General → Save new captures in**, choose **Game folders** (default) for a subfolder per game or app, or **Main folder** to keep all new screenshots, replays, and recordings together. Existing files stay where they are.

## Screenshots

The shutter sound confirms that Flare captured a frame. The preview confirms the file was saved. Flare can capture a second screenshot while saving the first. It saves shots in order and finishes accepted shots before quitting. If both slots are busy, Flare skips additional shots and reports that it is busy.

Turn on **Settings → Screenshots → True Lossless** to preserve the RGB values returned by Windows. There is no size cap or automatic quality reduction. Files can be large.

| Capture source | True Lossless file | What Flare keeps |
| --- | --- | --- |
| Native SDR | PNG | 8-bit sRGB values for each channel |
| Native HDR | OpenEXR (.exr) | Linear scRGB values in 16-bit floating point, including negative values and bright highlights |
| OBS selected directly | PNG | The original file supplied by OBS |

Use an OpenEXR viewer for HDR files. Flare tone maps the preview only. With True Lossless enabled, failed native captures report an error instead of switching to SDR or OBS. If you select OBS directly by turning off **Native HDR and SDR screenshots**, the PNG reflects the OBS scene and its color processing.

**AVIF is the default** for native screenshots. New configurations start at quality 100 with 4:4:4 chroma and an 8 MB file size limit. Even at quality 100, AVIF can change pixel values. Flare lowers quality as needed to fit the cap while keeping the original resolution and HDR metadata. The built-in rav1e encoder reuses one prepared frame across quality retries. Turning off True Lossless restores your previous AVIF settings.

**GPU color conversion (experimental)** applies only to native AVIF and is off by default. Enable it in **Settings → Screenshots** to convert the captured frame and generate its popup with Direct3D 11 before readback. This avoids holding both the full RGB frame and the converted planes in CPU memory. The GPU needs a temporary output buffer and the first use compiles a shader. If the GPU is already busy, CPU conversion may be faster. Flare tries CPU conversion on the same frame if the GPU path fails. Small rounding differences between the two paths are possible.

## Replays and recording

With **Match display HDR mode** enabled, Flare uses 10-bit Rec. 2100 PQ for HDR and 8-bit Rec. 709 for SDR. Home shows the connected OBS profile's color mode alongside the encoder. When Windows HDR changes on the primary display, Flare restarts its own OBS instance after recording and pending replay saves finish. Unsaved replay history clears. A paused buffer stays paused. Flare leaves external OBS instances, streams and virtual cameras alone.

Flare requests two B-frames for AMD AV1 when supported to improve compression at the selected bitrate. Explicit B-frame settings are preserved.

The replay buffer defaults to 30 seconds and can be set from 15 seconds to 15 minutes. **Always Ready** keeps the buffer running. **On-Demand** starts the capture engine when it detects a fullscreen game and puts it back into standby after idle time.

OBS setup selects a hardware encoder based on your GPU. The video size presets are tuned for 1440p at 60 fps with AV1. Flare uses the display and encoder settings detected during setup.

| Preset | 30-second replay | 10-minute recording |
| --- | ---: | ---: |
| 75 MB/min | ~38 MB | ~750 MB |
| 150 MB/min (default) | ~75 MB | ~1.5 GB |
| 300 MB/min | ~150 MB | ~3 GB |

These are targets, including one audio track. Actual size varies with scene complexity and variable bitrate encoding.

Choose a preset under **Settings → Video & replay**. OBS stays open when you switch. **Save any replay you want to keep before switching**, since changing the preset or replay length clears an active buffer. During recording, Flare applies the latest selection after the recording ends.

For manual OBS configuration, see the [OBS setup reference](obs_blueprint/README.md).

## Build from source

Use Rust stable with the Windows MSVC toolchain and Visual Studio Build Tools with the C++ workload.

```powershell
cargo build --release --locked
cargo test --locked
```

The executable is written to `target\release\flare.exe`.

To compare CPU and GPU conversion on a live Windows monitor, run `cargo test --release --locked live_color_conversion -- --ignored --nocapture`. It alternates capture paths, skips the first pair and reports median time through color conversion. It saves no screenshots and fails if GPU conversion falls back to the CPU.

### Optional in-process AVIF encoder

The v1.1.0 Windows package includes this encoder. For a local build, put CMake (4.2 or newer for Visual Studio 2026), NASM and Perl on `PATH` alongside the Windows build tools. Git for Windows includes Perl in its `usr\bin` directory. For an x64 MSVC build, run

```powershell
./scripts/package-windows.ps1
```

Leave **Fast AVIF encoding** on to use the bundled libaom encoder. It reads Flare's YUV planes directly, including during size-limit retries. The log identifies this path as `libaom-native` or `libaom-native-allintra`. If the codec fails, Flare tries FFmpeg when installed and then rav1e. Turning the setting off selects rav1e directly. The same file-size limit applies to every AVIF encoder.

When distributing a build with libaom, include the [license](licenses/libaom-LICENSE.txt) and [patent notice](licenses/libaom-PATENTS.txt).

The PowerShell script tests and builds the optimized x64 release with `native-aom` and matches Rust's static MSVC runtime to libaom. It writes the ZIP and SHA-256 checksum under `target/dist` without publishing them.

## Feedback

For capture or setup issues, include your Windows version, OBS version, GPU, HDR setting, and steps to reproduce in a [GitHub issue](https://github.com/HassanB117/Flare/issues). Remove local paths and credentials from any logs you share.

## License

[MIT](LICENSE)
