//! Flare Dashboard — pure-Rust `egui` (`eframe`) compact dark desktop window.
//!
//! Runs as an on-demand child process (`flare.exe --dashboard`) communicating over
//! anonymous stdin/stdout JSON-lines pipes so closing the window reclaims 100% of GPU/UI memory.

pub mod captures;
pub mod hotkey_input;

use std::collections::BTreeSet;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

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
    MIN_REPLAY_BUFFER_SECONDS, ScreenshotConfig, VIDEO_PRESETS_MB, estimated_video_mb,
    format_replay_duration, recommended_replay_buffer_ram_mb, video_kbps_for_target,
};
use crate::core::autostart;
use crate::core::gamebar;
use crate::core::xbox_share::XboxShareRuntimeStatus;
use crate::ui::dashboard::captures::{
    CaptureEntry, format_bytes, open_capture_file, reveal_in_explorer, scan_captures,
};
use crate::ui::dashboard::hotkey_input::egui_combo_to_hotkey_string;
use crate::ui::ipc::{DashboardSnapshot, HostToUiMessage, SimpleDashboardAction, UiToHostMessage};

// Flare dark studio palette
const BG_BASE: Color32 = Color32::from_rgb(15, 18, 24);
const BG_TOPBAR: Color32 = Color32::from_rgb(19, 23, 31);
const BG_CARD: Color32 = Color32::from_rgb(24, 29, 39);
const BG_ELEVATED: Color32 = Color32::from_rgb(31, 38, 51);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(44, 52, 68);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(148, 163, 184);
const ACCENT_FLARE: Color32 = Color32::from_rgb(245, 130, 32);
const ACCENT_AMBER: Color32 = Color32::from_rgb(251, 191, 36);
const ACCENT_RED: Color32 = Color32::from_rgb(225, 45, 57);
const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const ACCENT_SKY: Color32 = Color32::from_rgb(56, 189, 248);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Home,
    Captures,
    Hotkeys,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureTypeFilter {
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
        .with_inner_size([860.0, 580.0])
        .with_min_inner_size([740.0, 500.0])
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

fn apply_flare_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_BASE;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(12, 14, 19);
    visuals.faint_bg_color = BG_ELEVATED;
    visuals.override_text_color = Some(TEXT_PRIMARY);

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.weak_bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(42, 50, 68);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(42, 50, 68);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_FLARE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = Color32::from_rgb(52, 60, 80);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(52, 60, 80);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_AMBER);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(245, 130, 32, 65);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_FLARE);

    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);

    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.spacing.item_spacing = Vec2::new(10.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.slider_width = 180.0;
    ctx.set_style_of(egui::Theme::Dark, style);
}

struct FlareDashboardApp {
    state: DashboardSnapshot,
    rx: mpsc::Receiver<HostToUiMessage>,
    stdout_lock: Mutex<io::Stdout>,
    tab: Tab,
    captures: Vec<CaptureEntry>,
    last_scan: Instant,
    game_filter: String,
    type_filter: CaptureTypeFilter,
    search_query: String,
    confirm_delete_path: Option<PathBuf>,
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

        let captures = scan_captures(&initial_cfg.output_dir);

        let initial_state = DashboardSnapshot {
            video_update: VideoUpdate::Current,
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

        Self {
            state: initial_state,
            rx,
            stdout_lock: Mutex::new(io::stdout()),
            tab: Tab::Home,
            captures,
            last_scan: Instant::now(),
            game_filter: "All Games".to_string(),
            type_filter: CaptureTypeFilter::All,
            search_query: String::new(),
            confirm_delete_path: None,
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

    fn refresh_captures(&mut self) {
        self.captures = scan_captures(&self.state.config.output_dir);
        self.last_scan = Instant::now();
    }

    fn drain_host_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                HostToUiMessage::Snapshot(snap) => {
                    let output_changed = snap.config.output_dir != self.state.config.output_dir;
                    self.state = *snap;
                    if output_changed {
                        self.refresh_captures();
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

    fn render_top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("flare_top_bar")
            .frame(
                Frame::new()
                    .fill(BG_TOPBAR)
                    .inner_margin(Margin::symmetric(18, 12))
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // Brand mark
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                    let painter = ui.painter();
                    painter.circle_filled(rect.center(), 10.0, ACCENT_FLARE);
                    painter.circle_filled(rect.center(), 6.5, BG_TOPBAR);
                    painter.circle_filled(rect.center(), 3.8, ACCENT_AMBER);

                    ui.label(
                        RichText::new("Flare")
                            .size(18.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    ui.add_space(8.0);
                    let (dot_color, status_text) = status_badge_info(
                        &self.state.status,
                        self.state.config.backend.obs.replay_buffer_seconds,
                    );
                    status_pill(ui, dot_color, &status_text);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mode_text = match self.state.config.idle_mode {
                            IdleMode::AlwaysReady => "Always Ready",
                            IdleMode::OnDemand => "On-Demand",
                        };
                        chip_badge(ui, mode_text, TEXT_SECONDARY, BG_ELEVATED);

                        let disp = &self.state.display;
                        let (disp_text, disp_color) = if disp.hdr_enabled {
                            (
                                format!(
                                    "{}x{} · HDR {}-bit",
                                    disp.width,
                                    disp.height,
                                    disp.bits_per_channel.max(10)
                                ),
                                ACCENT_AMBER,
                            )
                        } else {
                            (format!("{}x{} · SDR", disp.width, disp.height), ACCENT_SKY)
                        };
                        chip_badge(ui, &disp_text, disp_color, BG_ELEVATED);
                    });
                });

                ui.add_space(10.0);

                // Clean segmented navigation tabs
                ui.horizontal(|ui| {
                    self.nav_tab(ui, Tab::Home, "Home");
                    self.nav_tab(
                        ui,
                        Tab::Captures,
                        &format!("Captures ({})", self.captures.len()),
                    );
                    self.nav_tab(ui, Tab::Hotkeys, "Hotkeys");
                    self.nav_tab(ui, Tab::Settings, "Settings");

                    if let Some((msg, at)) = &self.banner_message {
                        if at.elapsed() < Duration::from_secs(3) {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new(msg).size(12.0).color(ACCENT_GREEN));
                            });
                        } else {
                            self.banner_message = None;
                        }
                    }
                });
            });
    }

    fn nav_tab(&mut self, ui: &mut egui::Ui, tab: Tab, label: &str) {
        let selected = self.tab == tab;
        let fill = if selected {
            Color32::from_rgba_unmultiplied(245, 130, 32, 34)
        } else {
            Color32::TRANSPARENT
        };
        let stroke = if selected {
            Stroke::new(1.0, ACCENT_FLARE)
        } else {
            Stroke::new(1.0, Color32::TRANSPARENT)
        };
        let text_color = if selected {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };

        let btn = Button::new(RichText::new(label).size(13.5).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(7));
        if ui.add(btn).clicked() {
            self.tab = tab;
            if tab == Tab::Captures {
                self.refresh_captures();
            }
        }
    }

    fn render_home_tab(&mut self, ui: &mut egui::Ui) {
        let is_recording = matches!(
            self.state.status,
            BackendStatus::Ready {
                recording_active: true,
                ..
            }
        );
        let is_standby = matches!(
            self.state.status,
            BackendStatus::Standby | BackendStatus::Disconnected
        );
        let replay_active = matches!(
            self.state.status,
            BackendStatus::Ready {
                replay_active: true,
                ..
            }
        );

        // Quick Actions 2x2 grid
        ui.label(
            RichText::new("Quick Actions")
                .size(14.0)
                .strong()
                .color(TEXT_SECONDARY),
        );
        ui.add_space(4.0);

        let replay_sec = self.state.config.backend.obs.replay_buffer_seconds;
        let replay_dur = format_replay_duration(replay_sec);
        let hk_replay = self.state.config.hotkeys.save_replay.clone();
        let hk_rec = self.state.config.hotkeys.toggle_recording.clone();
        let hk_shot = self.state.config.hotkeys.screenshot.clone();

        ui.columns(2, |cols| {
            let replay_sub = if is_standby {
                format!("Wakes engine and starts {replay_dur} RAM replay buffer")
            } else {
                "Saves instant replay clip (or long-press Xbox Share)".to_string()
            };
            if action_card(
                &mut cols[0],
                &format!("Save Last {replay_dur} Replay"),
                &replay_sub,
                &hk_replay,
                ACCENT_FLARE,
            ) {
                self.trigger(SimpleDashboardAction::SaveReplay);
            }

            cols[0].add_space(8.0);

            if action_card(
                &mut cols[0],
                "Take HDR / SDR AVIF Screenshot",
                if self.state.display.hdr_enabled {
                    "Native 10-bit BT.2020 PQ AVIF (or 1-click Xbox Share)"
                } else {
                    "Native BT.709 sRGB AVIF (or 1-click Xbox Share)"
                },
                &hk_shot,
                ACCENT_AMBER,
            ) {
                self.trigger(SimpleDashboardAction::TakeScreenshot);
            }

            if action_card(
                &mut cols[1],
                if is_recording {
                    "Stop Recording"
                } else {
                    "Start Recording"
                },
                if is_recording {
                    "Recording active — click to save Fragmented MP4"
                } else {
                    "Hardware AV1/HEVC · VBR · Fragmented MP4"
                },
                &hk_rec,
                if is_recording { ACCENT_RED } else { ACCENT_SKY },
            ) {
                self.trigger(SimpleDashboardAction::ToggleRecording);
            }

            cols[1].add_space(8.0);

            let (engine_title, engine_sub, engine_chip, engine_accent) = if is_standby {
                (
                    "Wake Capture Engine",
                    "Launch headless OBS with isolated FlareCapture profile",
                    "Standby",
                    ACCENT_GREEN,
                )
            } else {
                (
                    "Put Engine to Standby",
                    "Shut down headless OBS cleanly to drop GPU/RAM to 0%",
                    if replay_active { "Active" } else { "Paused" },
                    TEXT_SECONDARY,
                )
            };
            if action_card(
                &mut cols[1],
                engine_title,
                engine_sub,
                engine_chip,
                engine_accent,
            ) {
                self.trigger(SimpleDashboardAction::ToggleEngineStandby);
            }
        });

        ui.add_space(14.0);

        // Live OBS & Display Diagnostics Card
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Engine & Display Diagnostics")
                        .size(14.0)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Setup / Reset OBS Profile...").clicked() {
                        self.trigger(SimpleDashboardAction::RunBackendSetup);
                    }
                    if !is_standby
                        && ui
                            .button(if replay_active {
                                "Pause Replay Buffer"
                            } else {
                                "Resume Replay Buffer"
                            })
                            .clicked()
                    {
                        self.trigger(SimpleDashboardAction::ToggleReplayBuffer);
                    }
                });
            });
            ui.add_space(6.0);

            egui::Grid::new("diag_grid")
                .num_columns(2)
                .spacing([24.0, 6.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("OBS Profile").color(TEXT_SECONDARY));
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "{}  (ws://{}:{})",
                            self.state.config.backend.obs.profile,
                            self.state.config.backend.obs.ws_host,
                            self.state.config.backend.obs.ws_port
                        ));
                        if self.state.obs_setup_ready {
                            chip_badge(ui, "Profile Ready", ACCENT_GREEN, BG_ELEVATED);
                        } else {
                            chip_badge(ui, "Needs Setup", ACCENT_RED, BG_ELEVATED);
                        }
                    });
                    ui.end_row();

                    ui.label(RichText::new("Display Color").color(TEXT_SECONDARY));
                    let sync_note = if self.state.config.backend.obs.auto_match_display_hdr {
                        if self.state.display.hdr_enabled {
                            "Auto-synced -> OBS P010 / Rec. 2100 PQ"
                        } else {
                            "Auto-synced -> OBS NV12 / Rec. 709"
                        }
                    } else {
                        "Manual OBS color profile"
                    };
                    ui.label(format!(
                        "{}  ·  {sync_note}",
                        self.state.display.tray_label()
                    ));
                    ui.end_row();

                    ui.label(RichText::new("Xbox Share").color(TEXT_SECONDARY));
                    ui.horizontal(|ui| {
                        let summary = if self.state.config.xbox_share.enabled {
                            format!(
                                "1-Click: AVIF  ·  Hold ({}ms): {replay_dur} Replay",
                                self.state.config.xbox_share.long_press_ms
                            )
                        } else {
                            "Disabled".to_string()
                        };
                        ui.label(summary);
                        if self.state.gamebar_overridden {
                            chip_badge(ui, "Game Bar Overridden", ACCENT_GREEN, BG_ELEVATED);
                        } else {
                            chip_badge(ui, "Game Bar Active", ACCENT_AMBER, BG_ELEVATED);
                        }
                    });
                    ui.end_row();

                    ui.label(RichText::new("Captures Folder").color(TEXT_SECONDARY));
                    ui.horizontal(|ui| {
                        ui.label(self.state.config.output_dir.display().to_string());
                        if ui.small_button("Open").clicked() {
                            self.trigger(SimpleDashboardAction::OpenCapturesFolder);
                        }
                    });
                    ui.end_row();
                });

            if !self.state.obs_setup_ready && !self.state.obs_missing_items.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Missing: {}",
                        self.state.obs_missing_items.join(", ")
                    ))
                    .size(12.0)
                    .color(ACCENT_AMBER),
                );
            }
        });

        ui.add_space(14.0);

        // Recent captures preview
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Recent Captures").size(14.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("View all ->").clicked() {
                        self.tab = Tab::Captures;
                        self.refresh_captures();
                    }
                    if ui.small_button("Refresh").clicked() {
                        self.refresh_captures();
                    }
                });
            });
            ui.add_space(6.0);

            if self.captures.is_empty() {
                ui.label(
                    RichText::new("No captures yet — press Ctrl+Shift+F11 to snap your first AVIF screenshot.")
                        .color(TEXT_SECONDARY),
                );
            } else {
                for entry in self.captures.iter().take(4) {
                    ui.horizontal(|ui| {
                        let badge_col = match entry.kind {
                            captures::CaptureKind::Avif => ACCENT_AMBER,
                            captures::CaptureKind::Video => ACCENT_SKY,
                            captures::CaptureKind::Png => TEXT_SECONDARY,
                        };
                        chip_badge(ui, entry.kind.badge(), badge_col, BG_ELEVATED);
                        ui.label(RichText::new(&entry.game_name).strong());
                        ui.label(RichText::new(&entry.file_name).color(TEXT_SECONDARY));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("Explorer").clicked() {
                                reveal_in_explorer(&entry.path);
                            }
                            if ui.small_button("Open").clicked() {
                                open_capture_file(&entry.path);
                            }
                            ui.label(
                                RichText::new(format_bytes(entry.size_bytes))
                                    .size(12.0)
                                    .color(TEXT_SECONDARY),
                            );
                        });
                    });
                }
            }
        });
    }

    fn render_captures_tab(&mut self, ui: &mut egui::Ui) {
        // Refresh periodically if user navigated back after a capture
        if self.last_scan.elapsed() > Duration::from_secs(10) {
            self.refresh_captures();
        }

        let games: Vec<String> = {
            let mut set = BTreeSet::new();
            for item in &self.captures {
                set.insert(item.game_name.clone());
            }
            let mut list = vec!["All Games".to_string()];
            list.extend(set);
            list
        };
        if !games.contains(&self.game_filter) {
            self.game_filter = "All Games".to_string();
        }

        // Filter bar
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ComboBox::from_id_salt("game_filter_combo")
                    .selected_text(&self.game_filter)
                    .width(160.0)
                    .show_ui(ui, |ui| {
                        for game in &games {
                            ui.selectable_value(&mut self.game_filter, game.clone(), game);
                        }
                    });

                ui.selectable_value(&mut self.type_filter, CaptureTypeFilter::All, "All");
                ui.selectable_value(&mut self.type_filter, CaptureTypeFilter::Videos, "Videos");
                ui.selectable_value(
                    &mut self.type_filter,
                    CaptureTypeFilter::Screenshots,
                    "Screenshots",
                );

                ui.add(
                    TextEdit::singleline(&mut self.search_query)
                        .hint_text("Filter filename or game...")
                        .desired_width(180.0),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Open Folder").clicked() {
                        self.trigger(SimpleDashboardAction::OpenCapturesFolder);
                    }
                    if ui.button("Refresh").clicked() {
                        self.refresh_captures();
                    }
                });
            });
        });

        ui.add_space(10.0);

        let query = self.search_query.trim().to_ascii_lowercase();
        let filtered: Vec<CaptureEntry> = self
            .captures
            .iter()
            .filter(|item| {
                if self.game_filter != "All Games" && item.game_name != self.game_filter {
                    return false;
                }
                match self.type_filter {
                    CaptureTypeFilter::All => {}
                    CaptureTypeFilter::Videos => {
                        if item.kind.is_screenshot() {
                            return false;
                        }
                    }
                    CaptureTypeFilter::Screenshots => {
                        if !item.kind.is_screenshot() {
                            return false;
                        }
                    }
                }
                query.is_empty()
                    || item.file_name.to_ascii_lowercase().contains(&query)
                    || item.game_name.to_ascii_lowercase().contains(&query)
            })
            .cloned()
            .collect();

        if filtered.is_empty() {
            card_frame().show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(24.0);
                    ui.label(
                        RichText::new("No matching captures found.")
                            .size(14.0)
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(24.0);
                });
            });
            return;
        }

        let mut deleted_any = false;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for item in &filtered {
                    Frame::new()
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let badge_col = match item.kind {
                                    captures::CaptureKind::Avif => ACCENT_AMBER,
                                    captures::CaptureKind::Video => ACCENT_SKY,
                                    captures::CaptureKind::Png => TEXT_SECONDARY,
                                };
                                chip_badge(ui, item.kind.badge(), badge_col, BG_ELEVATED);

                                ui.vertical(|ui| {
                                    ui.label(RichText::new(&item.file_name).strong().size(13.5));
                                    ui.label(
                                        RichText::new(format!(
                                            "{}  ·  {}  ·  {}",
                                            item.game_name,
                                            item.modified_label,
                                            format_bytes(item.size_bytes)
                                        ))
                                        .size(11.5)
                                        .color(TEXT_SECONDARY),
                                    );
                                });

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let confirming =
                                        self.confirm_delete_path.as_ref() == Some(&item.path);
                                    if confirming {
                                        if ui
                                            .add(
                                                Button::new(
                                                    RichText::new("Confirm Delete")
                                                        .color(TEXT_PRIMARY),
                                                )
                                                .fill(ACCENT_RED),
                                            )
                                            .clicked()
                                        {
                                            if std::fs::remove_file(&item.path).is_ok() {
                                                deleted_any = true;
                                                self.banner_message = Some((
                                                    "Deleted capture".to_string(),
                                                    Instant::now(),
                                                ));
                                            }
                                            self.confirm_delete_path = None;
                                        }
                                        if ui.small_button("Cancel").clicked() {
                                            self.confirm_delete_path = None;
                                        }
                                    } else if ui.small_button("Delete").clicked() {
                                        self.confirm_delete_path = Some(item.path.clone());
                                    }

                                    if ui.small_button("Explorer").clicked() {
                                        reveal_in_explorer(&item.path);
                                    }
                                    if ui.small_button("Open").clicked() {
                                        open_capture_file(&item.path);
                                    }
                                });
                            });
                        });
                    ui.add_space(5.0);
                }
            });

        if deleted_any {
            self.refresh_captures();
        }
    }

    fn render_hotkeys_tab(&mut self, ui: &mut egui::Ui) {
        let mut config_changed = false;
        let replay_sec = self.state.config.backend.obs.replay_buffer_seconds;
        let replay_dur = format_replay_duration(replay_sec);

        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            // Xbox Controller Share Button card
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Xbox Controller Share Button Override")
                                .size(15.0)
                                .strong(),
                        );
                        ui.label(
                            RichText::new(self.state.xbox_share_status.summary())
                                .size(12.0)
                                .color(TEXT_SECONDARY),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.state.gamebar_overridden {
                            chip_badge(ui, "Game Bar Overridden", ACCENT_GREEN, BG_ELEVATED);
                        } else {
                            chip_badge(ui, "Game Bar Active", ACCENT_AMBER, BG_ELEVATED);
                        }
                    });
                });

                ui.add_space(10.0);

                // Clear mapping pills
                ui.columns(2, |cols| {
                    Frame::new()
                        .fill(BG_ELEVATED)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(&mut cols[0], |ui| {
                            ui.horizontal(|ui| {
                                chip_badge(ui, "1-Click", ACCENT_AMBER, BG_CARD);
                                ui.label(
                                    RichText::new("Take HDR / SDR AVIF Screenshot")
                                        .strong()
                                        .size(13.0),
                                );
                            });
                        });
                    Frame::new()
                        .fill(BG_ELEVATED)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(&mut cols[1], |ui| {
                            ui.horizontal(|ui| {
                                chip_badge(ui, "Long-Press", ACCENT_FLARE, BG_CARD);
                                ui.label(
                                    RichText::new(format!("Save Last {replay_dur} Replay"))
                                        .strong()
                                        .size(13.0),
                                );
                            });
                        });
                });

                ui.add_space(10.0);

                if setting_toggle_row(
                    ui,
                    "Enable Xbox Share Button Controls",
                    "Intercepts Share button over USB-C, Xbox Wireless Adapter, and Bluetooth (0% idle CPU)",
                    &mut self.state.config.xbox_share.enabled,
                ) {
                    config_changed = true;
                }

                let mut gamebar_ui = self.state.gamebar_overridden;
                if setting_toggle_row(
                    ui,
                    "Override Xbox Game Bar",
                    "Disables Windows GameDVR capture & Game Bar controller shortcut via HKCU (reversible, zero UAC)",
                    &mut gamebar_ui,
                ) {
                    self.state.gamebar_overridden = gamebar_ui;
                    self.state.config.xbox_share.override_game_bar = gamebar_ui;
                    self.trigger(SimpleDashboardAction::ToggleGameBarOverride);
                }

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Long-Press Hold Threshold").color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp = ui.add(
                            Slider::new(&mut self.state.config.xbox_share.long_press_ms, 250..=1500)
                                .suffix(" ms")
                                .step_by(50.0),
                        );
                        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                            config_changed = true;
                        }
                    });
                });
            });

            ui.add_space(10.0);

            // Keyboard Global Hotkeys card
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Keyboard Global Hotkeys").size(15.0).strong());
                        ui.label(
                            RichText::new(
                                "Click 'Record' on any action, then press your desired key combination. Changes save and apply live.",
                            )
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Reset Defaults").clicked() {
                            self.state.config.hotkeys = HotkeyConfig::default();
                            self.recording_hotkey = None;
                            self.hotkey_feedback =
                                Some(("Restored default hotkeys.".to_string(), false));
                            self.apply_config(Some("Default hotkeys restored"));
                        }
                    });
                });

                ui.add_space(12.0);

                let rows = [
                    (
                        RecordingHotkeyField::SaveReplay,
                        format!("Save Last {replay_dur} Replay"),
                        "Writes the RAM replay buffer to disk organized by active game",
                        self.state.config.hotkeys.save_replay.clone(),
                    ),
                    (
                        RecordingHotkeyField::ToggleRecording,
                        "Start / Stop Recording".to_string(),
                        "Toggles 10-bit hardware AV1/HEVC Fragmented MP4 recording",
                        self.state.config.hotkeys.toggle_recording.clone(),
                    ),
                    (
                        RecordingHotkeyField::Screenshot,
                        "Take HDR / SDR AVIF Screenshot".to_string(),
                        "Captures native 10-bit BT.2020 PQ HDR or BT.709 SDR AVIF",
                        self.state.config.hotkeys.screenshot.clone(),
                    ),
                ];

                for (field, title, desc, binding) in rows {
                    let is_recording = self.recording_hotkey == Some(field);
                    Frame::new()
                        .fill(BG_ELEVATED)
                        .stroke(Stroke::new(
                            1.0,
                            if is_recording {
                                ACCENT_FLARE
                            } else {
                                BORDER_SUBTLE
                            },
                        ))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(title).strong().size(14.0));
                                    ui.label(RichText::new(desc).size(12.0).color(TEXT_SECONDARY));
                                });

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if is_recording {
                                        if ui.button("Cancel").clicked() {
                                            self.recording_hotkey = None;
                                        }
                                        chip_badge(
                                            ui,
                                            "Press key combo... (Esc)",
                                            ACCENT_AMBER,
                                            BG_CARD,
                                        );
                                    } else {
                                        if ui.button("Record").clicked() {
                                            self.recording_hotkey = Some(field);
                                            self.hotkey_feedback = None;
                                        }
                                        chip_badge(ui, &binding, TEXT_PRIMARY, BG_CARD);
                                    }
                                });
                            });
                        });
                    ui.add_space(6.0);
                }

                if let Some((msg, is_err)) = &self.hotkey_feedback {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(msg)
                            .size(12.5)
                            .color(if *is_err { ACCENT_RED } else { ACCENT_GREEN }),
                    );
                }
            });
        });

        if config_changed {
            self.apply_config(Some("Xbox Share settings saved"));
        }
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        let mut config_changed = false;
        let previous_bitrate = self.state.config.backend.obs.video_bitrate_kbps;

        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            // 1. General & Storage
            card_frame().show(ui, |ui| {
                ui.label(RichText::new("General & Storage").size(14.5).strong());
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Captures Folder").color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Open").clicked() {
                            self.trigger(SimpleDashboardAction::OpenCapturesFolder);
                        }
                        if ui.button("Browse...").clicked()
                            && let Some(folder) = rfd::FileDialog::new()
                                .set_title("Choose Flare Captures Folder")
                                .set_directory(&self.state.config.output_dir)
                                .pick_folder()
                        {
                            self.state.config.output_dir = folder;
                            config_changed = true;
                            self.refresh_captures();
                        }
                    });
                });
                ui.label(
                    RichText::new(self.state.config.output_dir.display().to_string())
                        .size(12.5)
                        .color(TEXT_PRIMARY),
                );

                ui.add_space(8.0);

                let mut autostart_ui = self.state.autostart_enabled;
                if setting_toggle_row(
                    ui,
                    "Start with Windows",
                    "Launch Flare minimized in the system tray on Windows sign-in",
                    &mut autostart_ui,
                ) {
                    self.state.autostart_enabled = autostart_ui;
                    self.trigger(SimpleDashboardAction::ToggleAutoStart);
                }

                if setting_toggle_row(
                    ui,
                    "Desktop Notifications",
                    "Show a small preview in the bottom right after a capture is saved",
                    &mut self.state.config.notifications.toast,
                ) {
                    config_changed = true;
                }

                if setting_toggle_row(
                    ui,
                    "Audio Capture Cues",
                    "Play subtle confirmation sound on capture actions",
                    &mut self.state.config.notifications.sound,
                ) {
                    config_changed = true;
                }
            });

            ui.add_space(10.0);

            // 2. Idle Mode & On-Demand
            card_frame().show(ui, |ui| {
                ui.label(RichText::new("Idle Mode & On-Demand").size(14.5).strong());
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Engine Behavior").color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .selectable_label(
                                self.state.config.idle_mode == IdleMode::OnDemand,
                                "On-Demand (0% Idle)",
                            )
                            .clicked()
                            && self.state.config.idle_mode != IdleMode::OnDemand
                        {
                            self.state.config.idle_mode = IdleMode::OnDemand;
                            self.trigger(SimpleDashboardAction::ToggleIdleMode);
                        }
                        if ui
                            .selectable_label(
                                self.state.config.idle_mode == IdleMode::AlwaysReady,
                                "Always Ready",
                            )
                            .clicked()
                            && self.state.config.idle_mode != IdleMode::AlwaysReady
                        {
                            self.state.config.idle_mode = IdleMode::AlwaysReady;
                            self.trigger(SimpleDashboardAction::ToggleIdleMode);
                        }
                    });
                });

                ui.add_space(6.0);

                if setting_toggle_row(
                    ui,
                    "Auto-wake on Fullscreen Game",
                    "Uses Win32 EVENT_SYSTEM_FOREGROUND (zero polling) to wake OBS when a game launches",
                    &mut self.state.config.on_demand.auto_wake_on_fullscreen_game,
                ) {
                    config_changed = true;
                }

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Standby Idle Timeout").color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut secs = self.state.config.on_demand.standby_timeout_secs as u32;
                        let resp = ui.add(
                            Slider::new(&mut secs, 0..=600)
                                .suffix(" s")
                                .step_by(15.0),
                        );
                        if resp.changed() {
                            self.state.config.on_demand.standby_timeout_secs = secs as u64;
                        }
                        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                            config_changed = true;
                        }
                    });
                });

                ui.add_space(6.0);
                ui.label(
                    RichText::new("Extra Game Executables (always wake even in windowed mode)")
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut self.new_game_exe)
                            .hint_text("e.g. factorio.exe")
                            .desired_width(220.0),
                    );
                    if ui.button("Add").clicked() {
                        let trimmed = self.new_game_exe.trim().to_string();
                        if !trimmed.is_empty()
                            && !self
                                .state
                                .config
                                .on_demand
                                .extra_game_exes
                                .iter()
                                .any(|e| e.eq_ignore_ascii_case(&trimmed))
                        {
                            self.state.config.on_demand.extra_game_exes.push(trimmed);
                            self.new_game_exe.clear();
                            config_changed = true;
                        }
                    }
                });

                if !self.state.config.on_demand.extra_game_exes.is_empty() {
                    let mut remove_idx = None;
                    ui.horizontal_wrapped(|ui| {
                        for (idx, exe) in self
                            .state
                            .config
                            .on_demand
                            .extra_game_exes
                            .iter()
                            .enumerate()
                        {
                            if ui.small_button(format!("{exe}  x")).clicked() {
                                remove_idx = Some(idx);
                            }
                        }
                    });
                    if let Some(idx) = remove_idx {
                        self.state.config.on_demand.extra_game_exes.remove(idx);
                        config_changed = true;
                    }
                }
            });

            ui.add_space(10.0);

            // 3. Screenshots (Native HDR AVIF)
            card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("Screenshots (Native 10-bit HDR AVIF)")
                        .size(14.5)
                        .strong(),
                );
                ui.add_space(6.0);

                if setting_toggle_row(
                    ui,
                    "Native HDR / SDR AVIF Pipeline",
                    "Windows Graphics Capture -> 10-bit BT.2020 PQ AVIF (0% idle overhead)",
                    &mut self.state.config.screenshots.native_hdr_avif,
                ) {
                    config_changed = true;
                }

                if setting_toggle_row(
                    ui,
                    "Fast AVIF encoding",
                    "Use FFmpeg’s libaom CPU encoder when available. Keeps full color detail at 4:4:4.",
                    &mut self.state.config.screenshots.prefer_libaom,
                ) {
                    config_changed = true;
                }

                ui.horizontal(|ui| {
                    ui.label(RichText::new("File size limit").color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp = ui.add(
                            Slider::new(&mut self.state.config.screenshots.max_size_mb, 1..=ScreenshotConfig::MAX_SIZE_MB)
                                .suffix(" MB"),
                        );
                        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                            config_changed = true;
                        }
                    });
                });
                ui.label(RichText::new("Flare reduces quality only when needed to stay under the limit. Resolution stays the same.").small().color(TEXT_SECONDARY));

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Maximum AVIF quality").color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp = ui.add(
                            Slider::new(&mut self.state.config.screenshots.quality, 1..=100),
                        );
                        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                            config_changed = true;
                        }
                    });
                });

                ui.horizontal(|ui| {
                    ui.label(RichText::new("AV1 Encode Speed (10 = fastest)").color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp =
                            ui.add(Slider::new(&mut self.state.config.screenshots.speed, 1..=10));
                        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                            config_changed = true;
                        }
                    });
                });

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Chroma Subsampling").color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .selectable_label(
                                self.state.config.screenshots.chroma_subsampling
                                    == ChromaSubsampling::Cs444,
                                "4:4:4 (Best Quality)",
                            )
                            .clicked()
                        {
                            self.state.config.screenshots.chroma_subsampling =
                                ChromaSubsampling::Cs444;
                            config_changed = true;
                        }
                        if ui
                            .selectable_label(
                                self.state.config.screenshots.chroma_subsampling
                                    == ChromaSubsampling::Cs420,
                                "4:2:0 (Smaller / Universal)",
                            )
                            .clicked()
                        {
                            self.state.config.screenshots.chroma_subsampling =
                                ChromaSubsampling::Cs420;
                            config_changed = true;
                        }
                    });
                });

                if setting_toggle_row(
                    ui,
                    "Include Mouse Cursor",
                    "Show the cursor in native AVIF screenshots",
                    &mut self.state.config.screenshots.capture_cursor,
                ) {
                    config_changed = true;
                }

                if setting_toggle_row(
                    ui,
                    "Use OBS if native capture fails",
                    "OBS saves PNG when it fits. Larger screenshots are converted to SDR AVIF.",
                    &mut self.state.config.screenshots.fallback_to_backend,
                ) {
                    config_changed = true;
                }
            });

            ui.add_space(10.0);

            // 4. Replay Buffer & OBS Engine
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Replay Buffer & OBS Engine")
                            .size(14.5)
                            .strong(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Setup / Reset OBS Profile...").clicked() {
                            self.trigger(SimpleDashboardAction::RunBackendSetup);
                        }
                        if ui.button("Open config.toml").clicked() {
                            self.trigger(SimpleDashboardAction::OpenConfigFile);
                        }
                    });
                });
                ui.add_space(8.0);

                let obs = &mut self.state.config.backend.obs;
                let current_rb = obs.replay_buffer_seconds;
                ui.label(RichText::new("Video size per minute").size(13.5).strong());
                ui.add_space(4.0);
                ui.columns(3, |cols| {
                    for (col, mb) in cols.iter_mut().zip(VIDEO_PRESETS_MB) {
                        let bitrate = video_kbps_for_target(mb);
                        let selected = obs.video_bitrate_kbps == bitrate;
                        let text = RichText::new(format!("{mb} MB/min")).strong()
                            .color(if selected { BG_BASE } else { TEXT_PRIMARY });
                        let button = Button::new(text)
                            .fill(if selected { ACCENT_FLARE } else { BG_ELEVATED })
                            .stroke(Stroke::new(1.0, if selected { ACCENT_FLARE } else { BORDER_SUBTLE }))
                            .corner_radius(6);
                        if col.add_sized([col.available_width(), 34.0], button).clicked()
                            && (!selected || matches!(self.state.video_update, VideoUpdate::Failed(_))) {
                            obs.video_bitrate_kbps = bitrate;
                            config_changed = true;
                        }
                    }
                });
                ui.add_space(4.0);
                let kbps = obs.video_bitrate_kbps;
                let custom = if VIDEO_PRESETS_MB.into_iter().any(|mb| video_kbps_for_target(mb) == kbps) {
                    String::new()
                } else {
                    format!("Custom ≈ {:.0} MB/min · ", estimated_video_mb(kbps, 60))
                };
                ui.label(RichText::new(format!(
                    "{custom}{kbps} kbps video · {} replay ≈ {:.0} MB including audio",
                    format_replay_duration(current_rb), estimated_video_mb(kbps, current_rb)
                )).size(12.0).color(TEXT_PRIMARY));
                let (hint, color) = match &self.state.video_update {
                    VideoUpdate::Failed(reason) => (format!("Could not apply video settings. {reason} Select the preset to retry."), ACCENT_RED),
                    VideoUpdate::AfterRecording => ("Queued until recording stops. An active replay buffer will start fresh.".into(), ACCENT_AMBER),
                    VideoUpdate::OnConnect => ("Saved for the next capture engine connection.".into(), TEXT_SECONDARY),
                    VideoUpdate::Current => match self.state.status {
                        BackendStatus::Ready { recording_active: true, .. } => ("Changes wait for recording to stop, then reset any active replay buffer.".into(), ACCENT_AMBER),
                        BackendStatus::Ready { replay_active: true, .. } => ("Changes apply now and clear unsaved replay history. Save any clip you want to keep first.".into(), ACCENT_AMBER),
                        BackendStatus::Ready { .. } => ("Changes apply to the next recording or replay. Replay stays paused.".into(), TEXT_SECONDARY),
                        _ => ("Changes apply when the capture engine connects.".into(), TEXT_SECONDARY),
                    },
                };
                ui.label(RichText::new(hint).size(11.5).color(color));
                ui.add_space(10.0);

                // Duration, memory and bitrate are applied in one replay update.
                let ram_cap_mb = recommended_replay_buffer_ram_mb(current_rb, kbps);
                let ram_label = if ram_cap_mb >= 1024 {
                    format!("{:.1} GB", ram_cap_mb as f64 / 1024.0)
                } else {
                    format!("{ram_cap_mb} MB")
                };

                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "Replay Buffer Length: {}",
                                format_replay_duration(current_rb)
                            ))
                            .size(13.5)
                            .strong(),
                        );
                        ui.label(
                            RichText::new(format!(
                                "15 sec to 15 min · planned OBS memory limit {ram_label}"
                            ))
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp = ui.add(
                            Slider::new(
                                &mut self.state.config.backend.obs.replay_buffer_seconds,
                                MIN_REPLAY_BUFFER_SECONDS..=MAX_REPLAY_BUFFER_SECONDS,
                            )
                            .step_by(15.0)
                            .custom_formatter(|v, _| format_replay_duration(v.round() as u32)),
                        );
                        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                            config_changed = true;
                        }
                    });
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    for (secs, label) in [
                        (15u32, "15s"),
                        (30, "30s"),
                        (60, "1m"),
                        (120, "2m"),
                        (300, "5m"),
                        (600, "10m"),
                        (900, "15m"),
                    ] {
                        let selected =
                            self.state.config.backend.obs.replay_buffer_seconds == secs;
                        if ui.selectable_label(selected, label).clicked() && !selected {
                            self.state.config.backend.obs.replay_buffer_seconds = secs;
                            config_changed = true;
                        }
                    }
                });

                ui.add_space(8.0);

                ui.separator();

                if setting_toggle_row(
                    ui,
                    "Auto-Match Display HDR / SDR",
                    "Syncs FlareCapture profile between P010/2100PQ and NV12/709 before OBS starts",
                    &mut self.state.config.backend.obs.auto_match_display_hdr,
                ) {
                    config_changed = true;
                }

                if setting_toggle_row(
                    ui,
                    "Auto-Reconnect WebSocket",
                    "Reconnect with exponential backoff if OBS disconnects unexpectedly",
                    &mut self.state.config.backend.obs.auto_reconnect,
                ) {
                    config_changed = true;
                }

                if setting_toggle_row(
                    ui,
                    "Auto-Launch Headless OBS",
                    "Start OBS minimized to tray automatically when needed",
                    &mut self.state.config.backend.obs.auto_launch,
                ) {
                    config_changed = true;
                }

                if setting_toggle_row(
                    ui,
                    "Auto-Start Replay Buffer",
                    "Enable the RAM replay buffer automatically on engine startup",
                    &mut self.state.config.backend.obs.auto_start_replay_buffer,
                ) {
                    config_changed = true;
                }

                if setting_toggle_row(
                    ui,
                    "Stop OBS on Exit / Standby",
                    "Shut down Flare-launched OBS cleanly when exiting or entering standby",
                    &mut self.state.config.backend.obs.stop_obs_on_exit,
                ) {
                    config_changed = true;
                }
            });
        });

        if config_changed {
            let message = if previous_bitrate != self.state.config.backend.obs.video_bitrate_kbps {
                "Video preset selected"
            } else {
                "Settings saved"
            };
            self.apply_config(Some(message));
        }
    }
}

impl eframe::App for FlareDashboardApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain_host_messages(&ctx);
        self.handle_hotkey_recording(&ctx);

        self.render_top_bar(ui);

        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_BASE).inner_margin(Margin::same(16)))
            .show(ui, |ui| match self.tab {
                Tab::Home => self.render_home_tab(ui),
                Tab::Captures => self.render_captures_tab(ui),
                Tab::Hotkeys => self.render_hotkeys_tab(ui),
                Tab::Settings => self.render_settings_tab(ui),
            });
    }
}

fn card_frame() -> Frame {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
}

fn status_badge_info(status: &BackendStatus, replay_secs: u32) -> (Color32, String) {
    match status {
        BackendStatus::Standby => (TEXT_SECONDARY, "Standby (On-Demand)".to_string()),
        BackendStatus::Disconnected => (ACCENT_RED, "Disconnected".to_string()),
        BackendStatus::Connecting => (ACCENT_AMBER, "Connecting...".to_string()),
        BackendStatus::Reconnecting {
            attempt,
            max_attempts,
        } => (
            ACCENT_AMBER,
            format!("Reconnecting ({attempt}/{max_attempts})..."),
        ),
        BackendStatus::Ready {
            replay_active,
            recording_active,
        } => {
            if *recording_active {
                (ACCENT_RED, "Recording Active".to_string())
            } else if *replay_active {
                (
                    ACCENT_GREEN,
                    format!("Replay Ready · {}", format_replay_duration(replay_secs)),
                )
            } else {
                (ACCENT_AMBER, "Ready (Replay Paused)".to_string())
            }
        }
    }
}

fn status_pill(ui: &mut egui::Ui, dot_color: Color32, text: &str) {
    Frame::new()
        .fill(BG_ELEVATED)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                ui.painter().circle_filled(rect.center(), 4.0, dot_color);
                ui.label(RichText::new(text).size(12.0).color(TEXT_PRIMARY));
            });
        });
}

fn chip_badge(ui: &mut egui::Ui, text: &str, text_color: Color32, fill: Color32) {
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).strong().color(text_color));
        });
}

fn action_card(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    chip: &str,
    accent: Color32,
) -> bool {
    let desired = Vec2::new(ui.available_width(), 74.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
    let hovered = response.hovered();

    let fill = if hovered { BG_ELEVATED } else { BG_CARD };
    let border = if hovered { accent } else { BORDER_SUBTLE };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(10),
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );

    // Subtle left accent bar
    let bar = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 1.0, rect.top() + 12.0),
        Vec2::new(3.5, rect.height() - 24.0),
    );
    painter.rect_filled(bar, CornerRadius::same(2), accent);

    let inner = rect.shrink2(Vec2::new(16.0, 12.0));
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner));
    child.horizontal(|ui| {
        ui.label(RichText::new(title).size(14.5).strong().color(TEXT_PRIMARY));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            chip_badge(ui, chip, accent, BG_BASE);
        });
    });
    child.add_space(4.0);
    child.label(RichText::new(subtitle).size(12.0).color(TEXT_SECONDARY));

    response.clicked()
}

fn setting_toggle_row(ui: &mut egui::Ui, title: &str, desc: &str, value: &mut bool) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new(title).size(13.5).color(TEXT_PRIMARY));
            ui.label(RichText::new(desc).size(11.5).color(TEXT_SECONDARY));
        });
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

fn build_window_icon() -> egui::IconData {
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
                    (255, 206, 84)
                } else if dist <= 10.8 {
                    (22, 24, 30)
                } else {
                    (245, 130, 32)
                };
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = alpha;
            }
        }
    }

    egui::IconData {
        rgba,
        width: SIZE,
        height: SIZE,
    }
}
