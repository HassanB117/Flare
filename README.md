# Flare

An ultra-lightweight **Rust** screen and game capture companion for **Windows 11**, pairing a tiny native system-tray app with a stripped-down headless **OBS Studio** engine.

## Goals

- **High resolution, small files:** 10-bit hardware AV1 / HEVC video (`CQP`, Fragmented MP4) and 10-bit HDR AVIF stills (Phase 2).
- **True HDR accuracy:** `P010` + `Rec. 2100 (PQ)` ST.2084 video pipeline and native scRGB → BT.2020 PQ AVIF stills without SDR clipping.
- **Instant 30-second replay buffer** plus on-demand video recording and screenshots.
- **Ultra-light footprint:** Pure native Win32 tray app (~5–15 MB RAM, ~0% idle CPU). No Electron, Tauri, WebView2, or background polling loops.
- **Zero-touch OBS isolation:** Runs OBS with a dedicated `FlareCapture` profile and scene collection—never touches your existing OBS profiles.

## Architecture

```text
src/
├── main.rs            # Runtime bootstrap + native Win32 event loop
├── config/            # config.toml schema, defaults (Videos/Flare), load & reload
├── core/              # Event-driven controller, global hotkeys, active game detector, file organizer
├── ui/                # Native Win32 system tray icon/menu + Windows toast/sound feedback
└── backend/
    ├── mod.rs         # Clean CaptureBackend trait boundary (no OBS leakage into core/ui)
    ├── obs.rs         # All OBS-specific code (launch flags, obs-websocket v5, events)
    └── native_still.rs # (Phase 2) Windows Graphics Capture -> 10-bit HDR AVIF encoder
```

## Captures Layout

By default, captures are saved under your Windows **Videos** folder (`%USERPROFILE%\Videos\Flare`) and organized automatically by active game/window:

```text
<OutputDir>/
└── <GameName>/
    └── YYYY-MM-DD_HH-MM-SS.<ext>
```

Change `output_dir` anytime in `%APPDATA%\Flare\config.toml`.

## OBS Profile Setup

See [obs_blueprint/README.md](obs_blueprint/README.md) for the exact `FlareCapture` 10-bit HDR profile & scene collection blueprint (tailored for AMD RX 9060 XT 16GB hardware **10-bit AV1 / HEVC** via AMF, with notes for NVIDIA & Intel GPUs).

## Development

```powershell
cargo check
cargo test
cargo build --release
```

## Roadmap

- **Phase 0:** Setup, clean Rust scaffold, GitHub CI, and `FlareCapture` OBS blueprint.
- **Phase 1:** OBS-backed MVP (`ObsBackend`, global hotkeys, foreground game detection, auto-organizer, tray menu & notifications).
- **Phase 2:** Native true-HDR 10-bit AVIF screenshots via Windows Graphics Capture (`R16G16B16A16_FLOAT` → BT.2020 PQ).
- **Phase 3:** Idle modes (*Always Ready* / *On-Demand*), automatic SDR/HDR display awareness, reconnect resilience, and release polish.
