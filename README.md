# Flare

An ultra-lightweight **Rust** screen and game capture companion for **Windows 11**, pairing a tiny native system-tray app with a stripped-down headless **OBS Studio** engine.

## Goals

- **High resolution, small files:** 10-bit hardware AV1 / HEVC video (`CQP`, Fragmented MP4) and native 10-bit HDR AVIF stills.
- **True HDR accuracy:** `P010` + `Rec. 2100 (PQ)` ST.2084 video pipeline and native scRGB → 10-bit BT.2020 PQ AVIF stills without SDR clipping.
- **Instant replay buffer (15s – 15m)** plus on-demand video recording and native screenshots.
- **Xbox Controller Share Button override:** Replaces Windows Xbox Game Bar capture with **1-click = 10-bit HDR/SDR AVIF screenshot** and **long-press = save replay buffer** across USB-C, Xbox Wireless Adapter, and Bluetooth (zero polling via Microsoft `GameInput` + Win32 Raw Input HID).
- **Ultra-light footprint:** Pure native Win32 tray app (~5–15 MB RAM, ~0% idle CPU) with an on-demand pure-Rust `egui` Dashboard (left-click tray icon to open; closing exits the UI process so Windows reclaims 100% of GPU/UI memory). No Electron, Tauri, WebView2, or background polling loops.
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
    └── native_still/  # Native Windows Graphics Capture -> 10-bit HDR PQ / SDR AVIF encoder
```

## Captures Layout

By default, captures are saved under your Windows **Videos** folder (`%USERPROFILE%\Videos\Flare`) and organized automatically by active game/window:

```text
<OutputDir>/
└── <GameName>/
    └── YYYY-MM-DD_HH-MM-SS.<ext>
```

Change `output_dir` anytime in `%APPDATA%\Flare\config.toml`.

## OBS Profile Setup (One-Click Auto-Setup)

On first launch (or anytime via the tray menu → **Setup / Reset OBS Profile...**), Flare automatically:
- Detects your GPU (e.g., **AMD RX 9060 XT** → 10-bit `AMD HW AV1`, CQP 20, Balanced; also supports NVIDIA NVENC AV1/HEVC and Intel Arc QSV).
- Detects your primary monitor's native physical resolution (`P010`, `Rec. 2100 PQ`, Fragmented MP4, 30s RAM Replay Buffer, preview disabled).
- Shows a native Windows 1-click confirmation dialog and creates **only** an isolated `FlareCapture` profile and scene collection without touching your existing OBS profiles or scenes.
- Reuses your existing `obs-websocket` v5 settings if already enabled, or enables local WebSocket v5 (`127.0.0.1:4455`) with a generated password synced into `config.toml`.

Manual reference templates and settings are also documented in [obs_blueprint/README.md](obs_blueprint/README.md).

## Xbox Controller Share Button & Hotkeys

Flare overrides the Xbox Series X|S controller **Share button** from Xbox Game Bar (`HKCU`, reversible in 1 click, zero UAC):

| Controller Input | Action |
| --- | --- |
| **Xbox Share — One-Click** | Take 10-bit HDR / SDR AVIF Screenshot |
| **Xbox Share — Long-Press** (default `500 ms`) | Save Replay Buffer (`15s` – `15m`) |

Keyboard hotkeys are also configurable via the **Hotkeys** tab in the Dashboard or `%APPDATA%\Flare\config.toml`:

| Action | Default Hotkey |
| --- | --- |
| Save Last 30s Replay | `Ctrl+Shift+F10` |
| Start / Stop Recording | `Ctrl+Shift+F9` |
| Take Screenshot | `Ctrl+Shift+F11` |

## Native HDR AVIF Screenshots

Pressing `Ctrl+Shift+F11` (or **Take Screenshot** in the tray menu) runs Flare's zero-idle-overhead native capture pipeline — even if OBS is paused or disconnected:

1. Queries the foreground window's monitor HDR/SDR state via Win32 DisplayConfig (distinguishing true HDR from Windows 11 SDR Auto Color Management).
2. Captures a single `R16G16B16A16_FLOAT` scRGB frame (HDR) or `B8G8R8A8_UNORM` sRGB frame (SDR) via Windows Graphics Capture (`CreateFreeThreaded`), then immediately releases all GPU resources.
3. Converts scRGB → linear BT.2020 (preserving wide-gamut negative scRGB values) → SMPTE ST.2084 PQ → full-range 10-bit BT.2020 NCL YCbCr on a background worker thread.
4. Encodes a spec-compliant `.avif` with explicit CICP `colr` (`nclx`) metadata (`primaries=9, transfer=16, matrix=9, full_range` for HDR; `primaries=1, transfer=13, matrix=1, full_range` for SDR).

Tune `[screenshots]` in `%APPDATA%\Flare\config.toml` (`quality`, `speed`, `chroma_subsampling = "420" | "444"`, `capture_cursor`, `native_hdr_avif`, `fallback_to_backend`).

## Idle Modes & Display HDR Awareness

- **Always Ready (default):** Keeps headless OBS minimized with the 30-second replay buffer active whenever Flare is running.
- **On-Demand:** Runs only Flare's lightweight native Win32 tray app (~5–15 MB RAM, 0% capture engine overhead). Uses Win32 `EVENT_SYSTEM_FOREGROUND` (zero background polling) to automatically wake OBS when a fullscreen game (or any exe listed in `on_demand.extra_game_exes`) comes to the foreground, and returns to standby after `on_demand.standby_timeout_secs` (default `180`s) of desktop idle. Native HDR/SDR AVIF screenshots stay instant even in standby.
- **Automatic SDR/HDR Sync:** Before launching OBS, Flare automatically syncs only the isolated `FlareCapture` profile between `P010` / `2100PQ` (Windows HDR ON) and `NV12` / `709` (Windows HDR OFF), shows live display HDR/SDR status in the tray via `WM_DISPLAYCHANGE`, and notifies if HDR is toggled mid-session.
- **Reconnect Resilience & Polish:** Exponential backoff WebSocket reconnection (`1s → 2s → 4s → 8s → 15s`, up to 6 attempts) on unexpected OBS disconnects, single-instance mutex guard, and one-click **Start with Windows** (`HKCU\...\Run`) in the tray menu.

## Development

```powershell
cargo check
cargo test
cargo build --release
```

## Roadmap

- **Phase 0 (Done):** Setup, clean Rust scaffold, GitHub CI, and `FlareCapture` OBS blueprint.
- **Phase 1 (Done):** OBS-backed MVP (`ObsBackend`, global hotkeys, foreground game detection, auto-organizer, tray menu & notifications).
- **Phase 2 (Done):** Native true-HDR 10-bit AVIF screenshots via Windows Graphics Capture (`R16G16B16A16_FLOAT` → BT.2020 PQ).
- **Phase 3 (Done):** Idle modes (*Always Ready* / *On-Demand*), automatic SDR/HDR display awareness & profile sync, WebSocket reconnect resilience, single-instance guard, and Start with Windows polish.
