//! Native Win32 system tray icon and context menu (`tray-icon`).

use std::collections::HashMap;

use anyhow::{Context, Result};
use tray_icon::menu::{Menu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::backend::BackendStatus;
use crate::config::HotkeyConfig;
use crate::core::FlareAction;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    Idle,
    Ready,
    Recording,
}

pub struct TrayController {
    tray_icon: TrayIcon,
    icon_idle: Icon,
    icon_ready: Icon,
    icon_recording: Icon,
    current_state: TrayState,
    replay_seconds: u32,
    hotkeys: HotkeyConfig,
    status_item: MenuItem,
    save_replay_item: MenuItem,
    toggle_rec_item: MenuItem,
    screenshot_item: MenuItem,
    toggle_replay_item: MenuItem,
    menu_actions: HashMap<MenuId, FlareAction>,
}

impl TrayController {
    pub fn new(hotkeys: HotkeyConfig, replay_seconds: u32) -> Result<Self> {
        let icon_idle = build_badge_icon([120, 128, 142], [185, 192, 204])?;
        let icon_ready = build_badge_icon([245, 130, 32], [255, 206, 84])?;
        let icon_recording = build_badge_icon([225, 45, 57], [255, 130, 130])?;

        let status_item = MenuItem::new("Flare — Connecting...", false, None);
        let save_replay_item = MenuItem::new(
            format!(
                "Save Last {}s Replay ({})",
                replay_seconds, hotkeys.save_replay
            ),
            true,
            None,
        );
        let toggle_rec_item = MenuItem::new(
            format!("Start Recording ({})", hotkeys.toggle_recording),
            true,
            None,
        );
        let screenshot_item = MenuItem::new(
            format!("Take Screenshot ({})", hotkeys.screenshot),
            true,
            None,
        );
        let toggle_replay_item = MenuItem::new("Pause Replay Buffer", true, None);
        let open_folder_item = MenuItem::new("Open Captures Folder", true, None);
        let open_config_item = MenuItem::new("Open Config File", true, None);
        let reload_config_item = MenuItem::new("Reload Config", true, None);
        let setup_obs_item = MenuItem::new("Setup / Reset OBS Profile...", true, None);
        let quit_item = MenuItem::new("Quit Flare", true, None);

        let menu = Menu::new();
        menu.append(&status_item)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&save_replay_item)?;
        menu.append(&toggle_rec_item)?;
        menu.append(&screenshot_item)?;
        menu.append(&toggle_replay_item)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&open_folder_item)?;
        menu.append(&open_config_item)?;
        menu.append(&reload_config_item)?;
        menu.append(&setup_obs_item)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit_item)?;

        let mut menu_actions = HashMap::new();
        menu_actions.insert(save_replay_item.id().clone(), FlareAction::SaveReplay);
        menu_actions.insert(toggle_rec_item.id().clone(), FlareAction::ToggleRecording);
        menu_actions.insert(screenshot_item.id().clone(), FlareAction::TakeScreenshot);
        menu_actions.insert(
            toggle_replay_item.id().clone(),
            FlareAction::ToggleReplayBuffer,
        );
        menu_actions.insert(
            open_folder_item.id().clone(),
            FlareAction::OpenCapturesFolder,
        );
        menu_actions.insert(open_config_item.id().clone(), FlareAction::OpenConfigFile);
        menu_actions.insert(reload_config_item.id().clone(), FlareAction::ReloadConfig);
        menu_actions.insert(setup_obs_item.id().clone(), FlareAction::RunBackendSetup);
        menu_actions.insert(quit_item.id().clone(), FlareAction::Quit);

        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Flare — Starting...")
            .with_icon(icon_idle.clone())
            .build()
            .context("failed to create Windows system tray icon")?;

        Ok(Self {
            tray_icon,
            icon_idle,
            icon_ready,
            icon_recording,
            current_state: TrayState::Idle,
            replay_seconds,
            hotkeys,
            status_item,
            save_replay_item,
            toggle_rec_item,
            screenshot_item,
            toggle_replay_item,
            menu_actions,
        })
    }

    pub fn menu_actions(&self) -> HashMap<MenuId, FlareAction> {
        self.menu_actions.clone()
    }

    pub fn update_status(&mut self, status: &BackendStatus) {
        let (state, status_label, tooltip, rec_label, replay_label) = match status {
            BackendStatus::Disconnected => (
                TrayState::Idle,
                "Flare — Disconnected".to_string(),
                "Flare — Disconnected",
                format!("Start Recording ({})", self.hotkeys.toggle_recording),
                "Reconnect Capture Engine",
            ),
            BackendStatus::Connecting => (
                TrayState::Idle,
                "Flare — Connecting...".to_string(),
                "Flare — Connecting to OBS...",
                format!("Start Recording ({})", self.hotkeys.toggle_recording),
                "Connecting...",
            ),
            BackendStatus::Ready {
                replay_active,
                recording_active,
            } => {
                if *recording_active {
                    (
                        TrayState::Recording,
                        "Flare — Recording...".to_string(),
                        "Flare — Recording Active",
                        format!("Stop Recording ({})", self.hotkeys.toggle_recording),
                        if *replay_active {
                            "Pause Replay Buffer"
                        } else {
                            "Resume Replay Buffer"
                        },
                    )
                } else if *replay_active {
                    (
                        TrayState::Ready,
                        format!("Flare — Replay Ready ({}s)", self.replay_seconds),
                        "Flare — 30s Replay Buffer Ready",
                        format!("Start Recording ({})", self.hotkeys.toggle_recording),
                        "Pause Replay Buffer",
                    )
                } else {
                    (
                        TrayState::Idle,
                        "Flare — Replay Paused".to_string(),
                        "Flare — Ready (Replay Paused)",
                        format!("Start Recording ({})", self.hotkeys.toggle_recording),
                        "Resume Replay Buffer",
                    )
                }
            }
        };

        self.status_item.set_text(status_label);
        self.toggle_rec_item.set_text(rec_label);
        self.toggle_replay_item.set_text(replay_label);
        let _ = self.tray_icon.set_tooltip(Some(tooltip));

        if state != self.current_state {
            self.current_state = state;
            let icon = match state {
                TrayState::Idle => self.icon_idle.clone(),
                TrayState::Ready => self.icon_ready.clone(),
                TrayState::Recording => self.icon_recording.clone(),
            };
            let _ = self.tray_icon.set_icon(Some(icon));
        }
    }

    pub fn update_hotkeys(&mut self, hotkeys: HotkeyConfig) {
        self.hotkeys = hotkeys;
        self.save_replay_item.set_text(format!(
            "Save Last {}s Replay ({})",
            self.replay_seconds, self.hotkeys.save_replay
        ));
        self.screenshot_item.set_text(format!(
            "Take Screenshot ({})",
            self.hotkeys.screenshot
        ));
        let rec_prefix = if self.current_state == TrayState::Recording {
            "Stop Recording"
        } else {
            "Start Recording"
        };
        self.toggle_rec_item
            .set_text(format!("{rec_prefix} ({})", self.hotkeys.toggle_recording));
    }
}

/// Generates a crisp 32x32 anti-aliased Flare badge icon in memory (~4 KB, zero external assets).
fn build_badge_icon(outer: [u8; 3], inner: [u8; 3]) -> Result<Icon> {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let center = (SIZE as f32 - 1.0) / 2.0;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * SIZE + x) * 4) as usize;

            if dist <= 14.5 {
                let alpha = if dist >= 13.5 {
                    ((14.5 - dist).clamp(0.0, 1.0) * 255.0) as u8
                } else {
                    255
                };
                let (r, g, b) = if dist <= 6.2 {
                    (inner[0], inner[1], inner[2])
                } else if dist <= 10.8 {
                    (22, 24, 30)
                } else {
                    (outer[0], outer[1], outer[2])
                };
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = alpha;
            }
        }
    }

    Icon::from_rgba(rgba, SIZE, SIZE).context("failed to build tray icon from RGBA buffer")
}
