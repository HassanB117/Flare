//! Flare Dashboard — pure-Rust `egui` (`eframe`) compact dark desktop window.
//!
//! Runs as an on-demand child process (`flare.exe --dashboard`) communicating over
//! anonymous stdin/stdout JSON-lines pipes so closing the window reclaims 100% of GPU/UI memory.

pub mod captures;
pub mod hotkey_input;

mod health;
mod home;
mod library;
mod settings;
mod widgets;
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use widgets::*;

use anyhow::Result;
use eframe::egui::{
    self, Align, Button, Color32, ComboBox, CornerRadius, Frame, Key, Layout, Margin, RichText,
    ScrollArea, Sense, Slider, Stroke, TextEdit, Vec2, ViewportBuilder, ViewportCommand,
};

use crate::backend::native_still::display::query_primary_display_summary;
use crate::backend::obs_setup::{SetupStatus, check_setup_status};
use crate::backend::{BackendStatus, VideoUpdate};
use crate::config::{
    ChromaSubsampling, Config, HotkeyConfig, IdleMode, MAX_REPLAY_BUFFER_SECONDS,
    MIN_REPLAY_BUFFER_SECONDS, ScreenshotConfig, VIDEO_PRESETS, format_replay_duration,
    recommended_replay_buffer_ram_mb,
};
use crate::core::autostart;
use crate::core::gamebar;
use crate::core::xbox_share::XboxShareRuntimeStatus;
use crate::ui::dashboard::captures::{
    CaptureEntry, format_bytes, open_capture_file, reveal_in_explorer, scan_captures,
};
use crate::ui::dashboard::hotkey_input::egui_combo_to_hotkey_string;
use crate::ui::ipc::{DashboardSnapshot, HostToUiMessage, SimpleDashboardAction, UiToHostMessage};

use super::theme::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Home,
    Health,
    Captures,
    Hotkeys,
    Settings,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum CaptureTypeFilter {
    #[default]
    All,
    Videos,
    Screenshots,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordingHotkeyField {
    SaveReplay,
    ToggleRecording,
    Screenshot,
}

/// Entrypoint for `flare.exe --dashboard`.
pub fn run_dashboard_process() -> Result<()> {
    let icon = build_window_icon();

    let viewport = ViewportBuilder::default()
        .with_title("Flare")
        .with_decorations(false)
        .with_inner_size([520.0, 860.0])
        .with_min_inner_size([500.0, 480.0])
        .with_icon(Arc::new(icon));

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Flare",
        native_options,
        Box::new(|cc| {
            apply_flare_theme(&cc.egui_ctx);
            Ok(Box::new(FlareDashboardApp::new(cc.egui_ctx.clone())))
        }),
    )
    .map_err(|err| anyhow::anyhow!("eframe dashboard exited with error: {err}"))
}

struct FlareDashboardApp {
    state: DashboardSnapshot,
    rx: mpsc::Receiver<HostToUiMessage>,
    stdout_lock: Mutex<io::Stdout>,
    tab: Tab,
    health: health::Monitor,
    library: library::Library,
    section: settings::Section,
    profile: home::Profile,
    recording_hotkey: Option<RecordingHotkeyField>,
    hotkey_feedback: Option<(String, bool)>,
    new_game_exe: String,
    banner_message: Option<(String, Instant)>,
}

impl FlareDashboardApp {
    fn new(ctx: egui::Context) -> Self {
        let initial_cfg = Config::load_or_create().unwrap_or_default();
        let initial_display = query_primary_display_summary();
        let (obs_setup_ready, obs_missing_items) =
            match check_setup_status(&initial_cfg.backend.obs) {
                Ok(SetupStatus::Ready) => (true, Vec::new()),
                Ok(SetupStatus::NeedsSetup { missing }) => (false, missing),
                Err(_) => (false, vec!["Unable to read OBS config".to_string()]),
            };

        let initial_state = DashboardSnapshot {
            sound_available: false,
            recording_started: None,
            video_update: VideoUpdate::Current,
            video_hdr: None,
            status: match initial_cfg.idle_mode {
                IdleMode::OnDemand => BackendStatus::Standby,
                IdleMode::AlwaysReady => BackendStatus::Connecting,
            },
            display: initial_display,
            config: initial_cfg,
            autostart_enabled: autostart::is_enabled(),
            gamebar_overridden: gamebar::is_overridden(),
            xbox_share_status: XboxShareRuntimeStatus::default(),
            obs_setup_ready,
            obs_missing_items,
        };

        let (tx, rx) = mpsc::channel::<HostToUiMessage>();
        std::thread::Builder::new()
            .name("flare-ui-ipc-reader".to_string())
            .spawn(move || {
                let stdin = io::stdin();
                let mut saw_shutdown = false;
                for line in stdin.lock().lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(msg) = serde_json::from_str::<HostToUiMessage>(trimmed) {
                        let is_shutdown = matches!(msg, HostToUiMessage::Shutdown);
                        if tx.send(msg).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                        if is_shutdown {
                            saw_shutdown = true;
                            break;
                        }
                    }
                }
                // If the host tray daemon closed stdin or crashed, close the dashboard
                // cleanly instead of leaving an orphaned window behind.
                if !saw_shutdown {
                    let _ = tx.send(HostToUiMessage::Shutdown);
                    ctx.request_repaint();
                }
            })
            .ok();

        Self::from_snapshot(initial_state, rx)
    }

    fn from_snapshot(state: DashboardSnapshot, rx: mpsc::Receiver<HostToUiMessage>) -> Self {
        let profile = home::Profile::load(&state.config.backend.obs.profile);
        Self {
            state,
            rx,
            stdout_lock: Mutex::new(io::stdout()),
            tab: Tab::Home,
            health: Default::default(),
            library: library::Library::default(),
            section: settings::Section::General,
            profile,
            recording_hotkey: None,
            hotkey_feedback: None,
            new_game_exe: String::new(),
            banner_message: None,
        }
    }

    fn send_to_host(&self, msg: UiToHostMessage) {
        if let Ok(mut json) = serde_json::to_string(&msg) {
            json.push('\n');
            if let Ok(mut out) = self.stdout_lock.lock() {
                let _ = out.write_all(json.as_bytes());
                let _ = out.flush();
            }
        }
    }

    fn trigger(&mut self, action: SimpleDashboardAction) {
        self.send_to_host(UiToHostMessage::TriggerAction(action));
    }

    fn apply_config(&mut self, notice: Option<&str>) {
        self.send_to_host(UiToHostMessage::ApplyConfig(Box::new(
            self.state.config.clone(),
        )));
        if let Some(msg) = notice {
            self.banner_message = Some((msg.to_string(), Instant::now()));
        }
    }

    fn drain_host_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                HostToUiMessage::Snapshot(snap) => {
                    if snap.config.output_dir != self.state.config.output_dir {
                        self.library = library::Library::default();
                    }
                    let preset_changed = self.profile.amd
                        && snap.config.backend.obs.amd_preset.is_some()
                        && self.profile.preset != snap.config.backend.obs.amd_preset;
                    if snap.config.backend.obs.profile != self.state.config.backend.obs.profile
                        || snap.obs_setup_ready != self.state.obs_setup_ready
                        || (snap.video_update == VideoUpdate::Current
                            && (self.state.video_update != VideoUpdate::Current
                                || preset_changed
                                || self.profile.fps != Some(snap.config.backend.obs.video_fps))
                            && matches!(snap.status, BackendStatus::Ready { .. }))
                        || (matches!(snap.status, BackendStatus::Ready { .. })
                            && !matches!(self.state.status, BackendStatus::Ready { .. }))
                    {
                        let updated = home::Profile::load(&snap.config.backend.obs.profile);
                        if updated.fps != self.profile.fps || updated.preset != self.profile.preset
                        {
                            self.health = Default::default();
                        }
                        self.profile = updated;
                    }
                    if !matches!(snap.status, BackendStatus::Ready { .. }) {
                        self.health = Default::default();
                    }
                    self.state = *snap;
                }
                HostToUiMessage::Health(sample) => {
                    if matches!(self.state.status, BackendStatus::Ready { .. }) {
                        self.health.receive(sample.map(|s| *s));
                    }
                }
                HostToUiMessage::Focus => {
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                HostToUiMessage::Shutdown => {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    fn handle_hotkey_recording(&mut self, ctx: &egui::Context) {
        let Some(field) = self.recording_hotkey else {
            return;
        };

        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = ev
            {
                if key == Key::Escape {
                    self.recording_hotkey = None;
                    self.hotkey_feedback = Some(("Cancelled.".to_string(), false));
                    return;
                }
                if let Some(combo) = egui_combo_to_hotkey_string(modifiers, key) {
                    if self.is_hotkey_conflict(field, &combo) {
                        self.hotkey_feedback = Some((
                            format!("'{combo}' is already assigned to another action."),
                            true,
                        ));
                        return;
                    }
                    match field {
                        RecordingHotkeyField::SaveReplay => {
                            self.state.config.hotkeys.save_replay = combo.clone();
                        }
                        RecordingHotkeyField::ToggleRecording => {
                            self.state.config.hotkeys.toggle_recording = combo.clone();
                        }
                        RecordingHotkeyField::Screenshot => {
                            self.state.config.hotkeys.screenshot = combo.clone();
                        }
                    }
                    self.recording_hotkey = None;
                    self.hotkey_feedback = Some((format!("Bound to {combo} (live)."), false));
                    self.apply_config(Some("Hotkeys updated"));
                    return;
                }
            }
        }
    }

    fn is_hotkey_conflict(&self, field: RecordingHotkeyField, candidate: &str) -> bool {
        let hk = &self.state.config.hotkeys;
        let others: [&str; 2] = match field {
            RecordingHotkeyField::SaveReplay => [&hk.toggle_recording, &hk.screenshot],
            RecordingHotkeyField::ToggleRecording => [&hk.save_replay, &hk.screenshot],
            RecordingHotkeyField::Screenshot => [&hk.save_replay, &hk.toggle_recording],
        };
        others
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(candidate))
    }
}

impl eframe::App for FlareDashboardApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain_host_messages(&ctx);
        self.handle_hotkey_recording(&ctx);

        self.render_top_bar(ui);
        if let Some((msg, at)) = &self.banner_message {
            let remaining = Duration::from_secs(3).saturating_sub(at.elapsed());
            if remaining.is_zero() {
                self.banner_message = None;
            } else {
                ctx.request_repaint_after(remaining);
                egui::Panel::bottom("notice")
                    .frame(Frame::new().fill(BG_CARD).inner_margin(8))
                    .show(ui, |ui| {
                        ui.colored_label(ACCENT_GREEN, msg);
                    });
            }
        }

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_BASE)
                    .inner_margin(Margin::symmetric(24, 16)),
            )
            .show(ui, |ui| match self.tab {
                Tab::Home => {
                    if let Some(action) = self.render_home_tab(ui) {
                        self.trigger(action);
                    }
                }
                Tab::Health => self.render_health(ui),
                Tab::Captures => self.render_library(ui),
                Tab::Hotkeys => self.render_hotkeys_tab(ui),
                Tab::Settings => self.render_settings_tab(ui),
            });
        resize_edges(&ctx);
    }
}

fn card_frame() -> Frame {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
}

fn setting_toggle_row(ui: &mut egui::Ui, title: &str, desc: &str, value: &mut bool) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width() - 52.0, 0.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.label(RichText::new(title).font(bold(14.5)).color(TEXT_PRIMARY));
                ui.label(RichText::new(desc).size(13.0).color(TEXT_SECONDARY));
            },
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if pill_switch(ui, value) {
                changed = true;
            }
        });
    });
    ui.add_space(4.0);
    changed
}

fn pill_switch(ui: &mut egui::Ui, on: &mut bool) -> bool {
    let desired = Vec2::new(38.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(desired, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }

    let bg = if *on { ACCENT_FLARE } else { BG_ELEVATED };
    let border = if *on { ACCENT_FLARE } else { BORDER_SUBTLE };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(10),
        bg,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );

    let knob_x = if *on {
        rect.right() - 10.0
    } else {
        rect.left() + 10.0
    };
    painter.circle_filled(egui::pos2(knob_x, rect.center().y), 7.0, TEXT_PRIMARY);

    response.changed()
}
