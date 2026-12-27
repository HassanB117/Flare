//! Native Win32 system tray icon and context menu (`tray-icon`).

use std::collections::HashMap;

use anyhow::{Context, Result};
use tray_icon::menu::{Menu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::backend::BackendStatus;
use crate::config::{IdleMode, clamp_replay_buffer_seconds, format_replay_duration};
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
    menu_actions: HashMap<MenuId, FlareAction>,
}

fn build_tray_menu() -> Result<(Menu, HashMap<MenuId, FlareAction>)> {
    let menu = Menu::new();
    let mut menu_actions = HashMap::new();
    for (label, action) in [
        ("Open Captures Folder", FlareAction::OpenCapturesFolder),
        ("Open Config File", FlareAction::OpenConfigFile),
        ("Reload Config", FlareAction::ReloadConfig),
        ("Setup / Reset OBS Profile...", FlareAction::RunBackendSetup),
    ] {
        let item = MenuItem::new(label, true, None);
        menu.append(&item)?;
        menu_actions.insert(item.id().clone(), action);
    }
    menu.append(&PredefinedMenuItem::separator())?;
    let quit_item = MenuItem::new("Quit Flare", true, None);
    menu.append(&quit_item)?;
    menu_actions.insert(quit_item.id().clone(), FlareAction::Quit);
    Ok((menu, menu_actions))
}

impl TrayController {
    pub fn new(replay_seconds: u32, idle_mode: IdleMode) -> Result<Self> {
        let icon_idle = build_badge_icon([120, 128, 142], [185, 192, 204])?;
        let icon_ready = build_badge_icon([245, 130, 32], [255, 206, 84])?;
        let icon_recording = build_badge_icon([225, 45, 57], [255, 130, 130])?;

        let initial_status = match idle_mode {
            IdleMode::AlwaysReady => "Flare — Connecting...",
            IdleMode::OnDemand => "Flare — Standby (On-Demand)",
        };

        let (menu, menu_actions) = build_tray_menu()?;

        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(initial_status)
            .with_icon(icon_idle.clone())
            .build()
            .context("failed to create Windows system tray icon")?;

        Ok(Self {
            tray_icon,
            icon_idle,
            icon_ready,
            icon_recording,
            current_state: TrayState::Idle,
            replay_seconds: clamp_replay_buffer_seconds(replay_seconds),
            menu_actions,
        })
    }

    pub fn menu_actions(&self) -> HashMap<MenuId, FlareAction> {
        self.menu_actions.clone()
    }

    pub fn update_status(&mut self, status: &BackendStatus) {
        let (state, tooltip) = match status {
            BackendStatus::Standby => (
                TrayState::Idle,
                "Flare — Standby (Screenshots Ready)".to_string(),
            ),
            BackendStatus::Disconnected => (
                TrayState::Idle,
                "Flare — Disconnected (Screenshots Ready)".to_string(),
            ),
            BackendStatus::Connecting => {
                (TrayState::Idle, "Flare — Connecting to OBS...".to_string())
            }
            BackendStatus::Reconnecting {
                attempt,
                max_attempts,
            } => (
                TrayState::Idle,
                format!("Flare — Reconnecting to OBS ({attempt}/{max_attempts})..."),
            ),
            BackendStatus::Ready {
                recording_active: true,
                ..
            } => (TrayState::Recording, "Flare — Recording Active".to_string()),
            BackendStatus::Ready {
                replay_active: true,
                ..
            } => (TrayState::Ready, self.replay_tooltip()),
            BackendStatus::Ready { .. } => {
                (TrayState::Idle, "Flare — Ready (Replay Paused)".to_string())
            }
        };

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

    fn replay_tooltip(&self) -> String {
        let dur = format_replay_duration(self.replay_seconds);
        format!("Flare — {dur} Replay Buffer Ready")
    }

    pub fn update_replay_duration(&mut self, seconds: u32) {
        self.replay_seconds = clamp_replay_buffer_seconds(seconds);
        if self.current_state == TrayState::Ready {
            let _ = self.tray_icon.set_tooltip(Some(self.replay_tooltip()));
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_click_menu_contains_only_utilities_and_quit() {
        let (menu, actions) = build_tray_menu().unwrap();
        let items = menu.items();
        let expected = [
            Some(FlareAction::OpenCapturesFolder),
            Some(FlareAction::OpenConfigFile),
            Some(FlareAction::ReloadConfig),
            Some(FlareAction::RunBackendSetup),
            None, // separator
            Some(FlareAction::Quit),
        ];
        assert_eq!(items.len(), expected.len());
        for (item, action) in items.iter().zip(expected) {
            assert_eq!(actions.get(item.id()), action.as_ref());
        }
    }
}
