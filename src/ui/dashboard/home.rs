use super::*;
use SimpleDashboardAction as Action;
use egui::{Align2, Painter, Pos2, Rect, pos2, vec2};

#[derive(Default)]
pub(super) struct Profile {
    video: Option<String>,
    encoder: Option<String>,
    pub(super) amd: bool,
    pub(super) preset: Option<crate::config::AmdPreset>,
    pub(super) fps: Option<u32>,
}

impl Profile {
    pub(super) fn load(name: &str) -> Self {
        crate::backend::obs_setup::obs_config_dir()
            .ok()
            .and_then(|root| {
                let dir = root.join("basic/profiles").join(name);
                let mut profile =
                    Self::parse(&std::fs::read_to_string(dir.join("basic.ini")).ok()?);
                if profile.amd {
                    profile.preset = std::fs::read(dir.join("recordEncoder.json"))
                        .ok()
                        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
                        .and_then(|value| serde_json::from_value(value["preset"].clone()).ok());
                }
                Some(profile)
            })
            .unwrap_or_default()
    }

    fn parse(ini: &str) -> Self {
        let mut section = "";
        let mut height = None;
        let mut fps = None;
        let mut fractional = false;
        let mut numerator = None;
        let mut denominator = None;
        let mut amd = false;
        let mut encoder = None;
        for line in ini.lines().map(str::trim) {
            if line.starts_with('[') {
                section = line;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            match (section, key.trim()) {
                ("[Video]", "OutputCY") => height = val.trim().parse::<u32>().ok(),
                ("[Video]", "FPSType") => fractional = val.trim() == "2",
                ("[Video]", "FPSNum") => numerator = val.trim().parse::<u32>().ok(),
                ("[Video]", "FPSDen") => denominator = val.trim().parse::<u32>().ok(),
                ("[Video]", "FPSInt") => fps = val.trim().parse::<u32>().ok(),
                ("[AdvOut]", "RecEncoder") => {
                    let id = val.trim().to_ascii_lowercase();
                    amd = id.ends_with("_texture_amf");
                    encoder = Some(
                        if id.contains("av1") {
                            "AV1"
                        } else if id.contains("hevc") || id.contains("h265") {
                            "HEVC"
                        } else if id.contains("264") {
                            "H.264"
                        } else {
                            "OBS profile"
                        }
                        .into(),
                    );
                }
                _ => {}
            }
        }
        if fractional {
            fps = numerator
                .zip(denominator)
                .and_then(|(n, d)| n.checked_div(d));
        }
        Self {
            amd,
            fps,
            preset: None,
            video: height.zip(fps).map(|(h, f)| format!("{h}p · {f} FPS")),
            encoder,
        }
    }
}

fn ring(p: &Painter, center: Pos2, radius: f32, color: Color32, label: &str) {
    use std::f32::consts::TAU;
    for segment in 0..8 {
        let points = (0..=12)
            .map(|i| {
                let angle = TAU / 8. * (segment as f32 + 0.04 + 0.92 * i as f32 / 12.);
                center + Vec2::angled(angle) * radius
            })
            .collect();
        p.add(egui::Shape::line(points, Stroke::new(4., color)));
    }
    p.text(
        center,
        Align2::CENTER_CENTER,
        label,
        bold((radius * 2.7 / label.len() as f32).clamp(11., 21.)),
        TEXT_PRIMARY,
    );
}

fn keycaps(p: &Painter, mut x: f32, y: f32, binding: &str) -> f32 {
    for key in binding.split('+').rev() {
        let galley = p.layout_no_wrap(key.trim().into(), bold(13.), TEXT_PRIMARY);
        let width = (galley.size().x + 16.).max(30.);
        let rect = Rect::from_center_size(pos2(x - width / 2., y), vec2(width, 26.));
        p.rect(
            rect,
            5,
            BG_ELEVATED,
            Stroke::new(1., Color32::from_gray(74)),
            egui::StrokeKind::Inside,
        );
        p.galley(rect.center() - galley.size() / 2., galley, TEXT_PRIMARY);
        x -= width + 6.;
    }
    x
}

impl FlareDashboardApp {
    pub(super) fn render_home_tab(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let size = ui.available_size();
        if size.x < 712. || size.y > size.x {
            return ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let size = vec2(ui.available_width().min(660.), size.y.clamp(600., 920.));
                    let rect = Rect::from_center_size(
                        ui.max_rect().center_top() + vec2(0., size.y / 2.),
                        size,
                    );
                    ui.advance_cursor_after_rect(rect);
                    self.draw_home(ui, rect, true)
                })
                .inner;
        }
        let rect = Rect::from_center_size(ui.max_rect().center(), size.min(vec2(1230., 660.)));
        self.draw_home(ui, rect, false)
    }

    fn draw_home(&mut self, ui: &mut egui::Ui, rect: Rect, stacked: bool) -> Option<Action> {
        let p = ui.painter().clone();
        let narrow = rect.width() < 840.;
        let gap = if narrow { 18. } else { 30. };
        let top = rect.top() + if stacked { 148. } else { rect.height() * 0.215 };
        let bottom = rect.bottom() - 46.;
        let rule = Stroke::new(1., BORDER_SUBTLE);
        p.hline(rect.x_range(), top, rule);
        p.hline(rect.x_range(), bottom, rule);
        let body = Rect::from_min_max(pos2(rect.left() + 6., top), pos2(rect.right() - 6., bottom));
        let (actions, details) = if stacked {
            let mid = body.center().y;
            p.hline(rect.x_range(), mid, rule);
            (body.with_max_y(mid), body.with_min_y(mid))
        } else {
            let split = rect.left() + rect.width() * 0.54;
            p.vline(split, top + gap..=bottom - gap, rule);
            (body.with_max_x(split - gap), body.with_min_x(split + gap))
        };
        let duration = format_replay_duration(self.state.config.backend.obs.replay_buffer_seconds);
        let recording = matches!(
            self.state.status,
            BackendStatus::Ready {
                recording_active: true,
                ..
            }
        );
        let buffered = matches!(
            self.state.status,
            BackendStatus::Ready {
                replay_active: true,
                ..
            }
        );
        let ready = matches!(self.state.status, BackendStatus::Ready { .. });
        let asleep = matches!(
            self.state.status,
            BackendStatus::Standby | BackendStatus::Disconnected
        );
        let (color, title, detail) = match self.state.status {
            BackendStatus::Standby => (TEXT_SECONDARY, "Standby", "Capture engine asleep"),
            BackendStatus::Disconnected => (ACCENT_RED, "Disconnected", "OBS offline"),
            BackendStatus::Connecting => (ACCENT_AMBER, "Connecting…", "Starting OBS"),
            BackendStatus::Reconnecting { .. } => {
                (ACCENT_AMBER, "Reconnecting…", "Waiting for OBS")
            }
            _ if recording => (
                ACCENT_RED,
                "Recording",
                if buffered {
                    "OBS connected · Replay ready"
                } else {
                    "OBS connected · Replay paused"
                },
            ),
            _ if buffered => (ACCENT_GREEN, "Replay ready", "OBS connected"),
            _ => (ACCENT_AMBER, "Replay paused", "OBS connected"),
        };
        let timer = if recording {
            if let Some(start) = self.state.recording_started {
                ui.ctx().request_repaint_after(Duration::from_secs(1));
                let t = (chrono::Local::now().timestamp() - start).max(0);
                format!("{:02}:{:02}", t / 60, t % 60)
            } else {
                "REC".into()
            }
        } else {
            duration.clone()
        };
        let radius = ((top - rect.top()) * 0.36).min(38.);
        let y = if stacked {
            rect.top() + 40.
        } else {
            (rect.top() + top) * 0.5 - 5.
        };
        let x = rect.left() + radius + 5.;
        ring(
            &p,
            pos2(x, y),
            radius,
            if recording {
                ACCENT_RED
            } else if buffered {
                ACCENT_FLARE
            } else {
                BORDER_SUBTLE
            },
            &timer,
        );
        let x = x + radius + 22.;
        p.circle_filled(pos2(x, y - 11.), 5., color);
        p.text(
            pos2(x + 16., y - 12.),
            Align2::LEFT_CENTER,
            title,
            bold(if narrow { 21. } else { 25. }),
            TEXT_PRIMARY,
        );
        let setup = !self.state.obs_setup_ready && !ready;
        let subt = if setup { "OBS setup required" } else { detail };
        p.text(
            pos2(x + 16., y + 15.),
            Align2::LEFT_CENTER,
            subt,
            font(15.),
            TEXT_SECONDARY,
        );
        let y = if stacked { top - 34. } else { y };
        let mut right = rect.right();
        let mut command = None;
        let mut button = |text: &str, glyph: &str, action: Action| {
            let w = p
                .layout_no_wrap(text.into(), bold(14.), TEXT_PRIMARY)
                .size()
                .x
                + 55.;
            let r = Rect::from_center_size(pos2(right - w / 2., y), vec2(w, 38.));
            if interaction(ui, r, text, text).clicked() {
                command = Some(action);
            }
            p.rect_stroke(
                r,
                7,
                Stroke::new(1., Color32::from_gray(76)),
                egui::StrokeKind::Inside,
            );
            icon(&p, pos2(r.left() + 21., y), glyph, 15., TEXT_PRIMARY);
            p.text(
                pos2(r.left() + 38., y),
                Align2::LEFT_CENTER,
                text,
                bold(14.),
                TEXT_PRIMARY,
            );
            right -= w + 12.;
        };
        if setup {
            button("Set up OBS", "\u{e713}", Action::RunBackendSetup);
        } else if !recording {
            button(
                if asleep { "Wake engine" } else { "Standby" },
                "\u{e7e8}",
                Action::ToggleEngineStandby,
            );
        }
        if ready {
            button(
                if buffered {
                    "Pause buffer"
                } else {
                    "Resume buffer"
                },
                if buffered { "\u{e769}" } else { "\u{e768}" },
                Action::ToggleReplayBuffer,
            );
        }
        let inset = if stacked {
            27.
        } else {
            actions.height() * 0.16
        };
        let heading = actions.top() + inset;
        let start = heading + 22.;
        let height = actions.bottom() - start - gap * 0.8;
        let left = actions.left();
        let right = details.left();
        let head = bold(if narrow { 19. } else { 22. });
        p.text(
            pos2(left, heading),
            Align2::LEFT_CENTER,
            "Quick actions",
            head.clone(),
            TEXT_PRIMARY,
        );
        let settings = p.text(
            pos2(right, details.top() + inset),
            Align2::LEFT_CENTER,
            "Capture settings",
            head,
            TEXT_PRIMARY,
        );
        let edit = Rect::from_center_size(settings.right_center() + vec2(22., 0.), vec2(32., 32.));
        if interaction(ui, edit, "edit", "Edit capture settings")
            .on_hover_text("Video & replay settings")
            .clicked()
        {
            self.section = settings::Section::Video;
            self.tab = Tab::Settings;
        }
        icon(&p, edit.center(), "\u{e70f}", 16., TEXT_PRIMARY);
        let cfg = &self.state.config;
        let hk = &cfg.hotkeys;
        let save = if buffered {
            format!("Save last {duration}")
        } else if ready {
            "Resume replay".into()
        } else {
            "Start replay".into()
        };
        for (i, (label, key, action)) in [
            (
                save.as_str(),
                &hk.save_replay,
                if buffered {
                    Action::SaveReplay
                } else {
                    Action::ToggleReplayBuffer
                },
            ),
            ("Screenshot", &hk.screenshot, Action::TakeScreenshot),
            (
                if recording {
                    "Stop recording"
                } else {
                    "Start recording"
                },
                &hk.toggle_recording,
                Action::ToggleRecording,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let row = Rect::from_min_size(
                pos2(left, start + i as f32 * height / 3.),
                vec2(actions.width(), height / 3.),
            );
            if i != 0 {
                p.hline(row.x_range(), row.top(), rule);
            }
            let enabled = i == 1 || ready || (asleep && !setup);
            if enabled && interaction(ui, row.shrink2(vec2(0., 3.)), i, label).clicked() {
                command = Some(action);
            }
            let center = row.left_center() + vec2(23., 0.);
            let fg = if enabled {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            };
            match i {
                0 => {
                    let stroke = Stroke::new(
                        2.,
                        if enabled {
                            ACCENT_FLARE
                        } else {
                            TEXT_SECONDARY
                        },
                    );
                    let points = (0..=36)
                        .map(|step| {
                            let angle = -2.36 + step as f32 * 5.05 / 36.;
                            center + Vec2::angled(angle) * 9.5
                        })
                        .collect::<Vec<_>>();
                    let tip = points[0];
                    p.add(egui::Shape::line(points, stroke));
                    p.add(egui::Shape::line(
                        vec![tip - vec2(0., 6.), tip, tip + vec2(6., 0.)],
                        stroke,
                    ));
                }
                1 => icon(&p, center, "\u{e722}", 22., fg),
                _ if recording => {
                    p.rect_filled(
                        Rect::from_center_size(center, Vec2::splat(16.)),
                        3,
                        ACCENT_RED,
                    );
                }
                _ => {
                    p.circle_filled(center, 8., ACCENT_RED);
                }
            }
            let end = keycaps(&p, row.right() - 7., center.y, key);
            let text = Rect::from_min_max(pos2(left + 48., row.top()), pos2(end, row.bottom()));
            clipped_text(&p, text, label, bold(if narrow { 16. } else { 18. }), fg);
        }
        let display = &self.state.display;
        let mode = match cfg.idle_mode {
            IdleMode::AlwaysReady => "Always Ready",
            IdleMode::OnDemand => "On-Demand",
        };
        let screen = display.tray_label();
        let encoder = self.profile.encoder.as_deref().unwrap_or("OBS");
        let video_format = match self.state.video_hdr.filter(|_| ready) {
            Some(true) => format!("{encoder} · 10-bit HDR"),
            Some(false) => format!("{encoder} · 8-bit SDR"),
            None => encoder.to_owned(),
        };
        for (i, (name, value)) in [
            ("Video", self.profile.video.as_deref().unwrap_or("—")),
            ("Encoder", video_format.as_str()),
            ("Display", screen.trim_start_matches("Display: ")),
            (
                "Screenshots",
                match (
                    cfg.screenshots.true_lossless,
                    cfg.screenshots.native_hdr_avif,
                ) {
                    (true, true) => "PNG / EXR",
                    (true, false) => "OBS PNG",
                    (false, true) => "AVIF",
                    (false, false) => "OBS",
                },
            ),
            ("Engine mode", mode),
        ]
        .into_iter()
        .enumerate()
        {
            let y = details.top() + inset + 22. + (i as f32 + 0.5) * height / 5.;
            p.text(
                pos2(right, y),
                Align2::LEFT_CENTER,
                name,
                font(16.),
                TEXT_SECONDARY,
            );
            p.text(
                pos2(rect.right() - 6., y),
                Align2::RIGHT_CENTER,
                value,
                bold(16.),
                TEXT_PRIMARY,
            );
        }
        let footer = Rect::from_min_max(pos2(rect.left(), bottom + 8.), rect.max);
        if interaction(ui, footer, "folder", "Open captures folder").clicked() {
            command = Some(Action::OpenCapturesFolder);
        }
        let folder = footer.left_center() + vec2(17., 0.);
        let outline = [
            (-9., -7.),
            (-2., -7.),
            (1., -4.),
            (9., -4.),
            (9., 7.),
            (-9., 7.),
        ];
        p.add(egui::Shape::closed_line(
            outline.map(|(x, y)| folder + vec2(x, y)).to_vec(),
            Stroke::new(1.5, TEXT_PRIMARY),
        ));
        clipped_text(
            &p,
            footer
                .shrink2(vec2(40., 0.))
                .with_max_x(footer.right() - 135.),
            &cfg.output_dir.display().to_string(),
            font(14.),
            TEXT_SECONDARY,
        );
        p.text(
            footer.right_center() - vec2(30., 0.),
            Align2::RIGHT_CENTER,
            "Open folder",
            bold(14.),
            TEXT_PRIMARY,
        );
        icon(
            &p,
            footer.right_center() - vec2(14., 0.),
            "\u{e8a7}",
            13.,
            TEXT_PRIMARY,
        );
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_rate_takes_precedence_over_stale_integer() {
        let p = Profile::parse(
            "[Video]\nFPSType=2\nFPSInt=60\nFPSNum=120\nFPSDen=1\n[AdvOut]\nRecEncoder=av1_texture_amf",
        );
        assert_eq!(p.fps, Some(120));
        assert!(p.amd);
    }

    #[test]
    fn reads_profile_without_assuming_video_defaults() {
        let profile = Profile::parse(
            "[Video]\r\nOutputCY=1440\r\nFPSInt=60\r\n[AdvOut]\r\nRecEncoder=h265_texture_amf\r\n",
        );
        assert_eq!(profile.encoder.as_deref(), Some("HEVC"));
        assert_eq!(profile.video.as_deref(), Some("1440p · 60 FPS"));
        assert!(
            Profile::parse("[Other]\nOutputCY=720\nFPSInt=30")
                .video
                .is_none()
        );
    }

    fn dashboard() -> FlareDashboardApp {
        FlareDashboardApp::from_snapshot(
            DashboardSnapshot {
                sound_available: true,
                recording_started: None,
                status: BackendStatus::Ready {
                    replay_active: true,
                    recording_active: false,
                },
                video_update: VideoUpdate::Current,
                video_hdr: None,
                display: crate::backend::native_still::display::DisplayColorSummary {
                    width: 2560,
                    height: 1440,
                    hdr_enabled: true,
                    bits_per_channel: 10,
                },
                config: Config::default(),
                autostart_enabled: false,
                gamebar_overridden: false,
                xbox_share_status: XboxShareRuntimeStatus::default(),
                obs_setup_ready: true,
                obs_missing_items: vec![],
            },
            mpsc::channel().1,
        )
    }

    #[test]
    fn dashboard_text_fits_minimum_width() {
        use settings::Section;
        let mut app = dashboard();
        let folder = tempfile::tempdir().unwrap();
        app.state.config.output_dir = folder.path().to_owned();
        let ctx = egui::Context::default();
        apply_flare_theme(&ctx);
        let mut overflow = Vec::new();
        app.health.request = Some(Instant::now());
        app.health.receive(Some(crate::backend::obs::CaptureHealth {
            source: Some("Windows Graphics Capture · fallback".into()),
            encoder: Some("av1_texture_amf".into()),
            ..Default::default()
        }));
        for (tab, section) in [
            (Tab::Home, Section::General),
            (Tab::Captures, Section::General),
            (Tab::Health, Section::General),
            (Tab::Hotkeys, Section::General),
            (Tab::Settings, Section::General),
            (Tab::Settings, Section::Engine),
            (Tab::Settings, Section::Screenshots),
            (Tab::Settings, Section::Video),
            (Tab::Settings, Section::Sound),
        ] {
            app.tab = tab;
            app.section = section;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500., 480.))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                app.render_top_bar(ui);
                egui::CentralPanel::default()
                    .frame(Frame::new().inner_margin(Margin::symmetric(24, 16)))
                    .show(ui, |ui| match tab {
                        Tab::Home => {
                            app.render_home_tab(ui);
                        }
                        Tab::Captures => app.render_library(ui),
                        Tab::Health => app.render_health(ui),
                        Tab::Hotkeys => app.render_hotkeys_tab(ui),
                        Tab::Settings => app.render_settings_tab(ui),
                    });
            });
            output.textures_delta.clear();
            for shape in output.shapes {
                if let egui::Shape::Text(text) = shape.shape {
                    let bounds = text.visual_bounding_rect();
                    if bounds.left() < -1. || bounds.right() > 501. {
                        overflow.push((tab, section, text.galley.text().to_owned(), bounds));
                    }
                }
            }
        }
        assert!(overflow.is_empty(), "{overflow:?}");
    }

    #[test]
    fn home_clicks_dispatch_actions_and_navigation_across_layouts() {
        for (size, ys) in [
            (vec2(520., 860.), [360., 430., 500.]),
            (vec2(760., 480.), [240., 300., 360.]),
            (vec2(1000., 576.), [290., 370., 450.]),
        ] {
            let ctx = egui::Context::default();
            apply_flare_theme(&ctx);
            let mut app = dashboard();
            let mut click = |pos| {
                let mut action = None;
                for event in [None, Some(true), Some(false)] {
                    let mut input = egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                        ..Default::default()
                    };
                    input.events.push(egui::Event::PointerMoved(pos));
                    if let Some(pressed) = event {
                        input.events.push(egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                    let mut output = ctx.run_ui(input, |ui| {
                        app.render_top_bar(ui);
                        egui::CentralPanel::default()
                            .frame(Frame::new().inner_margin(Margin::symmetric(24, 16)))
                            .show(ui, |ui| {
                                action = app.render_home_tab(ui).or(action);
                            });
                    });
                    output.textures_delta.clear();
                }
                action
            };
            assert!(matches!(click(pos2(140., ys[0])), Some(Action::SaveReplay)));
            assert!(matches!(
                click(pos2(140., ys[1])),
                Some(Action::TakeScreenshot)
            ));
            assert!(matches!(
                click(pos2(140., ys[2])),
                Some(Action::ToggleRecording)
            ));
            assert!(matches!(
                click(pos2(140., size.y - 30.)),
                Some(Action::OpenCapturesFolder)
            ));
            click(if size.x < 760. {
                pos2(190., 70.)
            } else {
                pos2(240., 26.)
            });
            assert_eq!(app.tab, Tab::Captures);
        }
    }
}
