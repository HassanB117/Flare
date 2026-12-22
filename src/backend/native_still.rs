//! Phase 2: Native True-HDR Screenshots (10-bit HDR AVIF).
//!
//! Planned pipeline (0% idle overhead, invoked strictly on hotkey press):
//! 1. Query target monitor HDR/SDR advanced color state via Win32 DisplayConfig.
//! 2. Grab a single `R16G16B16A16_FLOAT` scRGB (or SDR fallback) frame via Windows Graphics Capture.
//! 3. Convert scRGB -> 10-bit BT.2020 PQ ST.2084 (or clean sRGB for SDR) on a background worker thread.
//! 4. Encode to 10-bit AVIF with CICP metadata (`primaries=9, transfer=16, matrix=9`).
