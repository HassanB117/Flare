#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

mod backend;
mod config;
mod core;
mod ui;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc as std_mpsc};

use anyhow::{Context, Result};
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_SYSTEM_FOREGROUND,
    GetMessageW, MSG, PostMessageW, PostQuitMessage, RegisterClassW, TranslateMessage,
    WINDOW_EX_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_DISPLAYCHANGE,
    WM_INPUT, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};

use crate::backend::obs::ObsBackend;
use crate::backend::obs_setup::{
    SetupStatus, apply_obs_setup, build_setup_plan, check_setup_status,
    sync_existing_websocket_credentials,
};
use crate::config::Config;
use crate::core::hotkeys::HotkeyRegistry;
use crate::core::xbox_share::{self, GameInputShareGuard, ShareButtonEdge, XboxShareRuntimeStatus};
use crate::core::{CoreController, FlareAction, UiCommand};
use crate::ui::dialog;
use crate::ui::tray::TrayController;

const WM_APP_UI_WAKE: u32 = WM_APP + 1;

static SYSTEM_ACTION_TX: OnceLock<mpsc::UnboundedSender<FlareAction>> = OnceLock::new();

thread_local! {
    static UI_DRAIN_CALLBACK: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
}

struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    fn acquire() -> Option<Self> {
        let mutex = unsafe {
            CreateMutexW(
                None,
                false,
                w!("Local\\FlareCaptureCompanionSingleInstance"),
            )
        }
        .ok()?;

        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            let _ = unsafe { CloseHandle(mutex) };
            return None;
        }
        Some(Self(mutex))
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct WinEventHookGuard(HWINEVENTHOOK);

impl Drop for WinEventHookGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { UnhookWinEvent(self.0) };
        }
    }
}

struct HiddenEventWindow(HWND);

impl HiddenEventWindow {
    fn create() -> Option<Self> {
        unsafe {
            let hmodule = GetModuleHandleW(None).ok()?;
            let hinstance = HINSTANCE(hmodule.0);
            let class_name = w!("FlareHiddenEventWindow");

            let wc = WNDCLASSW {
                lpfnWndProc: Some(event_wnd_proc),
                hInstance: hinstance,
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                PCWSTR::null(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            )
            .ok()?;

            Some(Self(hwnd))
        }
    }

    fn hwnd(&self) -> HWND {
        self.0
    }
}

impl Drop for HiddenEventWindow {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
}

unsafe extern "system" fn event_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_ENTERIDLE
        && wparam.0 == windows::Win32::UI::WindowsAndMessaging::MSGF_MENU as usize
        && lparam.0 != 0
    {
        ui::tray::trim_frame(HWND(lparam.0 as *mut std::ffi::c_void));
        return LRESULT(0);
    }
    // These structs are valid only during the synchronous Windows menu callback.
    if lparam.0 != 0 && wparam.0 == 0 {
        if msg == windows::Win32::UI::WindowsAndMessaging::WM_MEASUREITEM
            && ui::tray::measure(unsafe {
                &mut *(lparam.0 as *mut windows::Win32::UI::Controls::MEASUREITEMSTRUCT)
            })
        {
            return LRESULT(1);
        }
        if msg == windows::Win32::UI::WindowsAndMessaging::WM_DRAWITEM
            && ui::tray::draw(unsafe {
                &*(lparam.0 as *const windows::Win32::UI::Controls::DRAWITEMSTRUCT)
            })
        {
            return LRESULT(1);
        }
    }
    if msg == WM_APP_UI_WAKE {
        UI_DRAIN_CALLBACK.with(|slot| {
            if let Ok(mut guard) = slot.try_borrow_mut()
                && let Some(ref mut drain) = *guard
            {
                drain();
            }
        });
        return LRESULT(0);
    }
    if msg == WM_DISPLAYCHANGE
        && let Some(tx) = SYSTEM_ACTION_TX.get()
    {
        let _ = tx.send(FlareAction::DisplayConfigChanged);
    } else if msg == WM_INPUT {
        xbox_share::handle_wm_input(lparam);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn foreground_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND
        && !hwnd.0.is_null()
        && let Some(tx) = SYSTEM_ACTION_TX.get()
    {
        let _ = tx.send(FlareAction::ForegroundWindowChanged(hwnd.0 as isize));
    }
}

struct TeeLogWriter {
    file: Arc<Mutex<File>>,
}

impl Write for TeeLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut f) = self.file.lock() {
            let _ = f.write_all(buf);
            let _ = f.flush();
        }
        #[cfg(debug_assertions)]
        {
            let _ = std::io::stderr().write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut f) = self.file.lock() {
            let _ = f.flush();
        }
        Ok(())
    }
}

fn log_file_path() -> Option<PathBuf> {
    let cfg_path = Config::config_path().ok()?;
    let dir = cfg_path.parent()?.parent()?;
    Some(dir.join("flare.log"))
}

fn open_log_file() -> Option<Arc<Mutex<File>>> {
    let path = log_file_path()?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let truncate = std::fs::metadata(&path)
        .map(|m| m.len() > 2 * 1024 * 1024)
        .unwrap_or(false);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(!truncate)
        .truncate(truncate)
        .open(&path)
        .ok()?;
    Some(Arc::new(Mutex::new(file)))
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("flare=info"));
    if let Some(file) = open_log_file() {
        let panic_file = file.clone();
        std::panic::set_hook(Box::new(move |info| {
            if let Ok(mut f) = panic_file.lock() {
                let _ = writeln!(f, "PANIC: {info}");
                let _ = f.flush();
            }
        }));
        let make_writer = move || TeeLogWriter { file: file.clone() };
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_target(false)
            .with_writer(make_writer)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .try_init();
    }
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
                if (cfg.backend.obs.ws_port != prev_port || cfg.backend.obs.ws_password != prev_pw)
                    && let Ok(path) = Config::config_path()
                {
                    let _ = cfg.save_to(&path);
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

    if !dialog::confirm_setup(&plan) {
        info!("User declined automatic OBS setup");
        return;
    }

    // The dashboard may have changed preferences while the user reviewed the plan.
    if interactive_force && Config::load_or_create().as_ref().ok() != Some(&*cfg) {
        dialog::show_error(
            "Flare — Settings changed",
            "Reopen setup to review the latest settings before applying them.",
        );
        return;
    }
    match apply_obs_setup(&plan, &mut cfg.backend.obs) {
        Ok(()) => {
            if let Ok(path) = Config::config_path()
                && let Err(err) = cfg.save_to(&path)
            {
                warn!(error = %err, "Failed to save updated config.toml after OBS setup");
            }
            if interactive_force || (plan.install_audio_plugin && plan.obs_currently_running) {
                dialog::setup_complete(&plan);
            }
        }
        Err(err) => {
            error!(error = %err, "Failed to apply OBS setup");
            let detail = format!("{err:#}");
            let hint = if detail.to_ascii_lowercase().contains("access is denied")
                || detail.contains("os error 5")
            {
                "\n\nTip: Windows Security -> Ransomware protection (Controlled Folder Access) \
                 may be blocking Flare from writing to your Videos folder. Allow flare.exe in \
                 Controlled Folder Access, or pick a captures folder outside Videos/Documents."
            } else {
                ""
            };
            dialog::show_error("Flare — Setup Failed", &format!("{detail}{hint}"));
        }
    }
}

fn main() {
    if std::env::args().any(|arg| arg == "--dialog") {
        if let Err(err) = dialog::run_dialog_process() {
            eprintln!("Flare dialog: {err:#}");
            std::process::exit(1);
        }
        return;
    }
    // Dedicated on-demand Dashboard UI child process (`flare.exe --dashboard`).
    // Closing the window exits this child completely so Windows reclaims 100% of GPU/UI memory.
    if std::env::args().any(|arg| arg == "--dashboard") {
        if let Err(err) = ui::dashboard::run_dashboard_process() {
            eprintln!("Flare dashboard error: {err:#}");
        }
        return;
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    init_logging();

    if let Err(err) = run_tray_app() {
        error!(error = %err, "Fatal Flare startup error");
        dialog::show_error("Flare — Startup Error", &format!("{err:#}"));
    }
}

fn run_tray_app() -> Result<()> {
    let Some(_instance_guard) = SingleInstanceGuard::acquire() else {
        dialog::show_info("Flare", "Flare is already running in your system tray.");
        return Ok(());
    };

    let mut cfg = Config::load_or_create()?;
    run_one_click_obs_setup(&mut cfg, false);

    info!(
        output_dir = %cfg.output_dir.display(),
        idle_mode = ?cfg.idle_mode,
        obs_profile = %cfg.backend.obs.profile,
        obs_collection = %cfg.backend.obs.collection,
        "Starting Flare"
    );

    let (action_tx, action_rx) = mpsc::unbounded_channel::<FlareAction>();
    let _ = SYSTEM_ACTION_TX.set(action_tx.clone());
    let (ui_tx, ui_rx) = std_mpsc::channel::<UiCommand>();

    // Native Win32 system tray + dynamic hotkey registry (zero background polling)
    let mut tray = TrayController::new(cfg.backend.obs.replay_buffer_seconds, cfg.idle_mode)?;
    let hotkey_map = Arc::new(RwLock::new(HashMap::<u32, FlareAction>::new()));
    let mut hotkey_registry = HotkeyRegistry::new(hotkey_map.clone())?;
    hotkey_registry.apply_config(&cfg.hotkeys)?;

    // Hidden top-level window for WM_DISPLAYCHANGE + WM_INPUT + WM_APP_UI_WAKE
    let event_window = HiddenEventWindow::create();
    let wake_hwnd_raw: isize = event_window
        .as_ref()
        .map(|w| w.hwnd().0 as isize)
        .unwrap_or(0);
    {
        let tx = action_tx.clone();
        xbox_share::install_edge_callback(move |edge| {
            let action = match edge {
                ShareButtonEdge::Pressed => FlareAction::XboxSharePressed,
                ShareButtonEdge::Released => FlareAction::XboxShareReleased,
            };
            let _ = tx.send(action);
        });
    }
    let _game_input_share_guard = GameInputShareGuard::start();
    let raw_input_share_active = event_window
        .as_ref()
        .is_some_and(|w| xbox_share::register_raw_input_share_listener(w.hwnd()));
    let xbox_share_status = XboxShareRuntimeStatus {
        game_input_active: _game_input_share_guard.is_some(),
        raw_input_active: raw_input_share_active,
    };
    let _fg_hook = WinEventHookGuard(unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    });

    // Push callbacks invoked directly by Win32 DispatchMessageW (zero polling!)
    {
        let tx = action_tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let open = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Right,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) && wake_hwnd_raw != 0
            {
                let owner = HWND(wake_hwnd_raw as *mut std::ffi::c_void);
                match ui::tray::popup(owner) {
                    Ok(Some(action)) => {
                        let _ = tx.send(action);
                    }
                    Ok(None) => {}
                    Err(err) => warn!(error=%err,"Could not open tray menu"),
                }
            }
            if open {
                let _ = tx.send(FlareAction::OpenDashboard);
            }
        }));
    }

    {
        let tx = action_tx.clone();
        let map = hotkey_map.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.state == HotKeyState::Pressed
                && let Ok(guard) = map.read()
                && let Some(action) = guard.get(&event.id)
            {
                let _ = tx.send(action.clone());
            }
        }));
    }

    // Wake hidden event window via PostMessageW (never dropped during modal tray menus/dialogs!)
    let ui_tx_locked = std::sync::Mutex::new(ui_tx);
    let ui_dispatch: Box<dyn Fn(UiCommand) + Send + Sync> = Box::new(move |cmd| {
        if let Ok(guard) = ui_tx_locked.lock()
            && guard.send(cmd).is_ok()
            && wake_hwnd_raw != 0
        {
            unsafe {
                let hwnd = HWND(wake_hwnd_raw as *mut std::ffi::c_void);
                let _ = PostMessageW(Some(hwnd), WM_APP_UI_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    });

    // Install UI-thread drain callback invoked directly by event_wnd_proc on WM_APP_UI_WAKE
    let setup_action_tx = action_tx.clone();
    let mut setup_worker: Option<std::thread::JoinHandle<()>> = None;
    UI_DRAIN_CALLBACK.with(move |slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            while let Ok(cmd) = ui_rx.try_recv() {
                match cmd {
                    UiCommand::UpdateStatus(status) => {
                        tray.update_status(&status);
                    }
                    UiCommand::ShowCapture(preview) => {
                        if let Err(err) = ui::preview::show(preview) {
                            warn!(error = %err, "Failed to display capture preview");
                        }
                    }
                    UiCommand::UpdateReplayDuration(secs) => {
                        tray.update_replay_duration(secs);
                    }
                    UiCommand::UpdateHotkeys(new_hotkeys) => {
                        if let Err(err) = hotkey_registry.apply_config(&new_hotkeys) {
                            warn!(error = %err, "Failed to update global hotkeys");
                        }
                    }
                    UiCommand::RunBackendSetupPrompt => {
                        // A modal setup process must not stall global hotkeys or the tray pump.
                        if setup_worker
                            .as_ref()
                            .is_none_or(|worker| worker.is_finished())
                        {
                            let tx = setup_action_tx.clone();
                            setup_worker = Some(std::thread::spawn(move || {
                                if let Ok(mut fresh_cfg) = Config::load_or_create() {
                                    run_one_click_obs_setup(&mut fresh_cfg, true);
                                    let _ = tx.send(FlareAction::ReloadConfig);
                                }
                            }));
                        }
                    }
                    UiCommand::Quit { after_preview } => {
                        if !after_preview || !ui::preview::quit_on_dismissal() {
                            unsafe { PostQuitMessage(0) };
                        }
                    }
                }
            }
        }));
    });

    // Dedicated lightweight Tokio runtime (2 worker threads) for CoreController + ObsBackend
    let controller_cfg = cfg.clone();
    let controller_action_tx = action_tx.clone();
    let backend_thread = std::thread::Builder::new()
        .name("flare-runtime".to_string())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("failed to build Tokio runtime");

            rt.block_on(async move {
                let backend = Box::new(
                    ObsBackend::new(controller_cfg.backend.obs.clone())
                        .with_output_dir(controller_cfg.output_dir.clone()),
                );
                let controller = CoreController::new(
                    controller_cfg,
                    backend,
                    ui_dispatch,
                    controller_action_tx,
                    xbox_share_status,
                );
                controller.run(action_rx).await;
            });
        })
        .context("failed to spawn Flare async runtime thread")?;

    // Pure native Win32 message loop — blocks in kernel at ~0% CPU until an event arrives
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Ensure controller shuts down cleanly before tearing down UI thread resources
    let _ = action_tx.send(FlareAction::Quit);
    let _ = backend_thread.join();

    UI_DRAIN_CALLBACK.with(|slot| {
        *slot.borrow_mut() = None;
    });

    info!("Flare exited cleanly");
    Ok(())
}
