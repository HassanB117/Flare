# `FlareCapture` OBS Blueprint (AMD Radeon RX 9060 XT 16GB)

Flare launches OBS silently with an **isolated profile and scene collection** so your existing OBS setup is never modified:

```powershell
obs64.exe --minimize-to-tray --startreplaybuffer --disable-updater --disable-missing-files-check --profile "FlareCapture" --collection "FlareCapture"
```

Because OBS stores your monitor's exact native resolution and Windows audio device IDs per machine, the safest one-time setup is to create a fresh profile & scene collection named **`FlareCapture`** in OBS and apply the exact settings below (reference config files are included in `profile/FlareCapture/` and `scenes/FlareCapture.json`).

---

## 1. Create Isolated Profile & Scene Collection

1. Open **OBS Studio**.
2. Top bar → **Profile → New** → name it **`FlareCapture`** *(do not run the Auto-Configuration Wizard)*.
3. Top bar → **Scene Collection → New** → name it **`FlareCapture`**.

---

## 2. Minimal 1-Scene Setup (Zero Bloat)

1. Rename the single scene to **`Capture`**.
2. Add **one** capture source (or both, with Game Capture on top):
   - **Display Capture** (`monitor_capture`) — Capture Method: **Windows 10 (1903 and up)** (WGC), **Force SDR**: **Unchecked** *(critical for true HDR pass-through)*.
   - *(Optional)* **Game Capture** (`game_capture`) — Mode: **Capture any fullscreen application**, **Force SDR**: **Unchecked**, **Allow Transparency**: **Unchecked**.
3. Keep only your default **Desktop Audio** (and optional Mic) in **Settings → Audio**; disable unused Global Audio Devices.
4. **Disable Preview:** Right-click the canvas → uncheck **Enable Preview** *(cuts GPU & RAM overhead while running headless in the tray)*.

---

## 3. Video & True HDR Settings

Open **Settings → Video**:
- **Base (Canvas) Resolution:** Native monitor resolution *(e.g. `2560x1440` or `3840x2160`)*
- **Output (Scaled) Resolution:** **Identical to Base** *(no rescaling)*
- **Integer FPS** — 60 by default. Choose 30, 60, 90 or 120 in Flare under **Settings → Video & replay**.

Open **Settings → Advanced → Video**:
- **Color Format:** **`P010 (10-bit, 4:2:0, 2 planes)`**
- **Color Space:** **`Rec. 2100 (PQ)`**
- **Color Range:** **`Limited`** *(standard for Rec. 2100 PQ HDR10 playback in Windows, Chrome, and editors)*
- **SDR White Level:** `300 nits` *(or match your Windows HDR SDR content brightness slider)*
- **HDR Nominal Peak Level:** `1000 nits` *(or match your display's peak brightness)*

---

## 4. Output: 10-bit Hardware AV1 + Fragmented MP4 (RX 9060 XT)

Open **Settings → Output → Output Mode: `Advanced`**:

### Recording Tab
- **Recording Path:** `%USERPROFILE%\Videos\Flare\_staging` *(keeping staging on the same drive as Flare's output folder makes file organization an instant atomic rename)*
- **Recording Format:** **`Fragmented MP4 (.mp4)`** *(crash-safe, directly playable & editable without remuxing)*
- **Video Encoder:** **`AMD HW AV1`** (`av1_texture_amf`)
  - *(Fallback if you ever need broader legacy player compatibility: **`AMD HW H.265 (HEVC)`** / `h265_texture_amf`)*
- **Rescale Output:** **Unchecked**
- **Encoder Settings (`AMD HW AV1`):**
  - **Rate Control** — `CQP`
  - **CQ Level** — 16 (Ultra). High uses 18, Balanced uses 20 and Efficient uses 22.
  - **B-frames** — 2 when supported.
  - **Keyframe Interval:** `2 s`
  - **Preset** — `Quality`
  - **Profile:** `main` *(AMF automatically uses 10-bit Main profile with `P010`)*
  - **Pre-Analysis / Look-ahead:** **OFF**
  - **VBAQ / Psycho Visual Tuning:** **OFF**
- **Audio Encoder** — `FFmpeg AAC` at `192 kbps`

### Replay Buffer Tab
- **Enable Replay Buffer:** **Checked**
- **Maximum Replay Time:** **`30 s`**
- **Maximum Memory** — `640 MB` for 30 seconds at 60 FPS and CQP 16. Flare adjusts this limit with frame rate, quality, duration and installed RAM. Restart OBS after migrating from VBR so the limit takes effect.

---

## 5. Enable OBS WebSocket v5 (Local Only)

1. Open **Tools → WebSocket Server Settings**.
2. Check **Enable WebSocket server**.
3. **Server Port:** `4455` (default).
4. Optional: keep authentication enabled and copy the password into `%APPDATA%\Flare\config.toml` under `[backend.obs] ws_password = "..."`.
5. In **Settings → General → System Tray**, check **Enable** and **Minimize to system tray when started**.

---

## Notes for Other GPUs (if Flare is shared later)
- **NVIDIA RTX 40/50** — `obs_nvenc_av1_tex` (AV1, CQP, preset `P5`).
- **NVIDIA RTX 20/30** — `obs_nvenc_hevc_tex` (HEVC `main10`, CQP, preset `P5`).
- **Intel Arc** — `obs_qsv11_av1` (AV1, CQP, `TU3`).
