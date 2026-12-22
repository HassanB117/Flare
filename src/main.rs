#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;
mod core;
mod ui;

use anyhow::Result;
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::config::Config;

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("flare=info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

fn main() -> Result<()> {
    init_logging();

    let cfg = Config::load_or_create()?;
    info!(
        output_dir = %cfg.output_dir.display(),
        obs_profile = %cfg.backend.obs.profile,
        obs_collection = %cfg.backend.obs.collection,
        "Flare initialized (Phase 0 scaffold)"
    );

    // Phase 1 will wire:
    // 1. Lightweight tokio runtime (2 worker threads) hosting ObsBackend + event router.
    // 2. Native Win32 GetMessageW loop hosting TrayController + HotkeyManager (~0% idle CPU).
    Ok(())
}
