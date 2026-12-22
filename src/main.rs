#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;
mod core;
mod ui;

use std::collections::HashMap;
use std::sync::{Arc, RwLock, mpsc as std_mpsc};

use anyhow::{Context, Result};
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tray_icon::menu::MenuEvent;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostQuitMessage, PostThreadMessageW, TranslateMessage,
    WM_APP,
};

use crate::backend::obs::ObsBackend;
use crate::backend::obs_setup::{
    self, SetupStatus, apply_obs_setup, build_setup_plan, check_setup_status,
    format_confirmation_message, sync_existing_websocket_credentials,
};
use crate::config::Config;
use crate::core::hotkeys::HotkeyRegistry;
use crate::core::{CoreController, FlareAction, UiCommand};
use crate::ui::dialog;
use crate::ui::tray::TrayController;

const WM_APP_UI_WAKE: u32 = WM_APP + 1;

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("flare=info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

/// Prompts the user for 1-click isolated OBS setup when `FlareCapture` is missing or requested.
fn run_one_click_obs_setup(cfg: &mut Config, interactive_force: bool) {
    let should_prompt = if interactive_force {
        true
    } else {
        match check_setup_status(&cfg.backend.obs) {
            Ok(SetupStatus::Ready) => {
                let prev_port = cfg.backend.obs.ws_port;
                let prev_pw = cfg.backend.obs.ws_password.clone();
                sync_existing_websocket_credentials(&mut cfg.backend.obs);
                if cfg.backend.obs.ws_port != prev_port || cfg.backend.obs.ws_password != prev_pw {
                    if let Ok(path) = Config::config_path() {
                        let _ = cfg.save_to(&path);
                    }
                }
                false
            }
            Ok(SetupStatus::NeedsSetup { missing }) => {
                info!(missing = ?missing, "OBS FlareCapture setup incomplete; prompting user");
                true
            }
            Err(err) => {
                warn!(error = %err, "Failed to inspect OBS setup status");
                false
            }
        }
    };

    if !should_prompt {
        return;
    }

    let plan = match build_setup_plan(cfg) {
        Ok(p) => p,
        Err(err) => {
            error!(error = %err, "Failed to build OBS setup plan");
            if interactive_force {
                dialog::show_error("Flare — Setup Error", &err.to_string());
            }
            return;
        }
    };

    let msg = format_confirmation_message(&plan);
    if !dialog::confirm_yes_no("Flare — One-Click OBS Setup", &msg) {
        info!("User declined automatic OBS setup");
        return;
    }

    match apply_obs_setup(&plan, &mut cfg.backend.obs) {
        Ok(()) => {
            if let Ok(path) = Config::config_path()
                && let Err(err) = cfg.save_to(&path)
            {
                warn!(error = %err, "Failed to save updated config.toml after OBS setup");
            }
            if interactive_force {
                dialog::show_info(
                    "Flare — Setup Complete",
                    &format!(
                        "Isolated '{}' profile & scene collection are ready!\n\n\
                         Encoder: {} (10-bit HDR, CQP 20)\n\
                         Resolution: {}x{} (P010, Rec. 2100 PQ)\n\
                         Captures Folder: {}\n\n\
                         If OBS is already running, restart Flare or reconnect from the tray menu.",
                        plan.profile_name,
                        plan.hardware.encoder.display_name,
                        plan.hardware.display_width,
                        plan.hardware.display_height,
                        plan.output_dir.display(),
                    ),
                );
            }
        }
        Err(err) => {
            error!(error = %err, "Failed to apply OBS setup");
            dialog::show_error("Flare — Setup Failed", &err.to_string());
        }
    }
}

fn main() -> Result<()> {
    init_logging();

    let mut cfg = Config::load_or_create()?;
    run_one_click_obs_setup(&mut cfg, false);

    info!(
        output_dir = %cfg.output_dir.display(),
        obs_profile = %cfg.backend.obs.profile,
        obs_collection = %cfg.backend.obs.collection,
        "Starting Flare"
    );

    let main_thread_id = unsafe { GetCurrentThreadId() };
    let (action_tx, action_rx) = mpsc::unbounded_channel::<FlareAction>();
    let (ui_tx, ui_rx) = std_mpsc::channel::<UiCommand>();

    // Native Win32 system tray + dynamic hotkey registry (zero background polling)
    let mut tray = TrayController::new(cfg.hotkeys.clone(), cfg.backend.obs.replay_buffer_seconds)?;
    let menu_map = Arc::new(tray.menu_actions());
    let hotkey_map = Arc::new(RwLock::new(HashMap::<u32, FlareAction>::new()));
    let mut hotkey_registry = HotkeyRegistry::new(hotkey_map.clone())?;
    hotkey_registry.apply_config(&cfg.hotkeys)?;

    // Push callbacks invoked directly by Win32 DispatchMessageW (zero polling!)
    {
        let tx = action_tx.clone();
        let map = menu_map.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if let Some(&action) = map.get(event.id()) {
                let _ = tx.send(action);
            }
        })));
    }
    {
        let tx = action_tx.clone();
        let map = hotkey_map.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.state == HotKeyState::Pressed
                && let Ok(guard) = map.read()
                && let Some(&action) = guard.get(&event.id)
            {
                let _ = tx.send(action);
            }
        }));
    }

    // Wake Win32 GetMessageW immediately whenever the async controller has a UI command
    let ui_tx_locked = std::sync::Mutex::new(ui_tx);
    let ui_dispatch: Box<dyn Fn(UiCommand) + Send + Sync> = Box::new(move |cmd| {
        if let Ok(guard) = ui_tx_locked.lock()
            && guard.send(cmd).is_ok()
        {
            unsafe {
                let _ = PostThreadMessageW(main_thread_id, WM_APP_UI_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    });

    // Dedicated lightweight Tokio runtime (2 worker threads) for CoreController + ObsBackend
    let controller_cfg = cfg.clone();
    let backend_thread = std::thread::Builder::new()
        .name("flare-runtime".to_string())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("failed to build Tokio runtime");

            rt.block_on(async move {
                let backend = Box::new(ObsBackend::new(controller_cfg.backend.obs.clone()));
                let controller = CoreController::new(controller_cfg, backend, ui_dispatch);
                controller.run(action_rx).await;
            });
        })
        .context("failed to spawn Flare async runtime thread")?;

    // Pure native Win32 message loop — blocks in kernel at ~0% CPU until an event arrives
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_APP_UI_WAKE {
                while let Ok(cmd) = ui_rx.try_recv() {
                    match cmd {
                        UiCommand::UpdateStatus(status) => {
                            tray.update_status(&status);
                        }
                        UiCommand::UpdateHotkeys(new_hotkeys) => {
                            if let Err(err) = hotkey_registry.apply_config(&new_hotkeys) {
                                warn!(error = %err, "Failed to update global hotkeys");
                            }
                            tray.update_hotkeys(new_hotkeys);
                        }
                        UiCommand::RunBackendSetupPrompt => {
                            if let Ok(mut fresh_cfg) = Config::load_or_create() {
                                run_one_click_obs_setup(&mut fresh_cfg, true);
                                let _ = obs_setup::check_setup_status(&fresh_cfg.backend.obs);
                            }
                        }
                        UiCommand::Quit => {
                            PostQuitMessage(0);
                        }
                    }
                }
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Ensure controller shuts down cleanly if WM_QUIT arrived externally
    let _ = action_tx.send(FlareAction::Quit);
    let _ = backend_thread.join();

    info!("Flare exited cleanly");
    Ok(())
}
