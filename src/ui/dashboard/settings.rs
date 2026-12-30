use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Section {
    #[default]
    General,
    Engine,
    Screenshots,
    Video,
    Sound,
}

impl FlareDashboardApp {
    pub(super) fn render_hotkeys_tab(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        ScrollArea::vertical()
            .id_salt("hotkeys")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Hotkeys").font(bold(24.0)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Restore defaults").clicked() {
                            self.state.config.hotkeys = HotkeyConfig::default();
                            self.recording_hotkey = None;
                            self.hotkey_feedback = None;
                            self.apply_config(Some("Default hotkeys restored"));
                        }
                    });
                });
                ui.colored_label(
                    TEXT_SECONDARY,
                    "Select a shortcut, then press a new key combination. Esc cancels.",
                );
                ui.add_space(4.0);
                let hk = &self.state.config.hotkeys;
                for (field, name, binding) in [
                    (
                        RecordingHotkeyField::SaveReplay,
                        "Save replay",
                        &hk.save_replay,
                    ),
                    (
                        RecordingHotkeyField::Screenshot,
                        "Screenshot",
                        &hk.screenshot,
                    ),
                    (
                        RecordingHotkeyField::ToggleRecording,
                        "Start or stop recording",
                        &hk.toggle_recording,
                    ),
                ] {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).font(bold(15.0)));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let listening = self.recording_hotkey == Some(field);
                            let label = if listening {
                                "Press keys…".to_string()
                            } else {
                                binding.replace('+', "  +  ")
                            };
                            if ui
                                .add_sized([190.0, 34.0], Button::new(label).selected(listening))
                                .clicked()
                            {
                                self.recording_hotkey = (!listening).then_some(field);
                                self.hotkey_feedback = None;
                            }
                        });
                    });
                    ui.separator();
                }
                if let Some((msg, error)) = &self.hotkey_feedback {
                    ui.colored_label(if *error { ACCENT_RED } else { ACCENT_GREEN }, msg);
                }
                ui.add_space(10.0);
                card_frame().show(ui, |ui| {
                    ui.label(RichText::new("Xbox Share button").font(bold(18.0)));
                    ui.colored_label(TEXT_SECONDARY, self.state.xbox_share_status.summary());
                    ui.add_space(4.0);
                    changed |= setting_toggle_row(
                        ui,
                        "Enable controller shortcuts",
                        &format!(
                            "Tap to take a screenshot. Hold to save the last {}.",
                            format_replay_duration(
                                self.state.config.backend.obs.replay_buffer_seconds
                            )
                        ),
                        &mut self.state.config.xbox_share.enabled,
                    );
                    let mut override_game_bar = self.state.gamebar_overridden;
                    if setting_toggle_row(
                        ui,
                        "Override Xbox Game Bar",
                        "Disable Windows Game DVR and the Game Bar controller shortcut.",
                        &mut override_game_bar,
                    ) {
                        self.state.gamebar_overridden = override_game_bar;
                        self.state.config.xbox_share.override_game_bar = override_game_bar;
                        self.trigger(SimpleDashboardAction::ToggleGameBarOverride);
                    }
                    ui.horizontal(|ui| {
                        ui.label("Hold duration");
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let r = ui.add(
                                Slider::new(
                                    &mut self.state.config.xbox_share.long_press_ms,
                                    250..=1500,
                                )
                                .suffix(" ms")
                                .step_by(50.0),
                            );
                            changed |= r.drag_stopped() || (r.changed() && !r.dragged());
                        });
                    });
                });
            });
        if changed {
            self.apply_config(Some("Controller settings saved"));
        }
    }

    pub(super) fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        let previous_cqp = self.state.config.backend.obs.video_cqp;
        let previous_fps = self.state.config.backend.obs.video_fps;

        ui.label(RichText::new("Settings").font(bold(24.0)));
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().button_padding.x = 7.;
            ui.spacing_mut().item_spacing.x = 5.;
            for (section, title) in [
                (Section::General, "General"),
                (Section::Video, "Video & replay"),
                (Section::Screenshots, "Screenshots"),
                (Section::Engine, "Engine"),
                (Section::Sound, "Sound"),
            ] {
                ui.selectable_value(&mut self.section, section, title);
            }
        });
        ui.add_space(10.0);

        let config_changed = ScrollArea::vertical()
            .id_salt(self.section)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                card_frame()
                    .show(ui, |ui| match self.section {
                        Section::General => self.general_settings(ui),
                        Section::Engine => self.engine_settings(ui),
                        Section::Screenshots => self.screenshots_settings(ui),
                        Section::Video => self.video_settings(ui),
                        Section::Sound => self.sound_settings(ui),
                    })
                    .inner
            })
            .inner;
        if config_changed {
            let message = if previous_fps != self.state.config.backend.obs.video_fps {
                "Frame rate saved"
            } else if previous_cqp != self.state.config.backend.obs.video_cqp {
                "Video quality saved"
            } else {
                "Settings saved"
            };
            self.apply_config(Some(message));
        }
    }

    fn general_settings(&mut self, ui: &mut egui::Ui) -> bool {
        let mut config_changed = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("General & storage").font(bold(18.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(concat!("Flare v", env!("CARGO_PKG_VERSION")))
                        .size(12.5)
                        .color(TEXT_SECONDARY),
                );
            });
        });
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
                    self.library = library::Library::default();
                }
            });
        });
        ui.label(
            RichText::new(self.state.config.output_dir.display().to_string())
                .size(12.5)
                .color(TEXT_PRIMARY),
        );

        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.label(RichText::new("Save new captures in").color(TEXT_SECONDARY));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let by_game = &mut self.state.config.organize_by_game;
                config_changed |= ui.selectable_value(by_game, false, "Main folder").changed();
                config_changed |= ui.selectable_value(by_game, true, "Game folders").changed();
            });
        });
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
            "Desktop notifications",
            "Show capture previews and status alerts in the bottom right.",
            &mut self.state.config.notifications.toast,
        ) {
            config_changed = true;
        }

        config_changed
    }
    fn sound_settings(&mut self, ui: &mut egui::Ui) -> bool {
        use crate::{config::SoundPack, ui::sound};
        let mut preview = None;
        let cfg = &mut self.state.config.notifications;
        let mut changed = setting_toggle_row(
            ui,
            "Capture sounds",
            if !self.state.sound_available {
                "Sounds paused until OBS can exclude Flare. Run OBS setup if the audio plugin is missing."
            } else if matches!(
                self.state.status,
                crate::backend::BackendStatus::Ready { .. }
            ) {
                "OBS excludes Flare sounds and previews from recordings and replays."
            } else {
                "Play sounds for captures and errors. Preview buttons work even when muted."
            },
            &mut cfg.sound,
        );
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Sound pack").font(bold(15.)));
            ui.add_space(14.);
            for (pack, label) in [
                (SoundPack::Minimal, "Minimal"),
                (SoundPack::Mechanical, "Mechanical"),
                (SoundPack::Digital, "Digital"),
            ] {
                changed |= ui
                    .selectable_value(&mut cfg.sound_pack, pack, label)
                    .changed();
            }
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("Volume").font(bold(15.)));
            ui.add_space(40.);
            let r = ui.add(Slider::new(&mut cfg.volume, 0..=100).suffix("%"));
            changed |= r.drag_stopped() || (r.changed() && !r.dragged());
        });
        ui.add_space(4.);
        ui.separator();
        for (cue, label) in sound::CUES {
            ui.push_id(label, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(label).font(font(15.)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut enabled = !cfg.muted_cues.contains(&cue);
                        if pill_switch(ui, &mut enabled) {
                            if enabled {
                                cfg.muted_cues.retain(|c| *c != cue);
                            } else {
                                cfg.muted_cues.push(cue);
                            }
                            changed = true;
                        }
                        if ui
                            .add_enabled(
                                self.state.sound_available && cfg.volume > 0,
                                Button::new("Preview"),
                            )
                            .on_hover_text(format!("Play {label}"))
                            .clicked()
                        {
                            preview = Some(UiToHostMessage::PreviewSound {
                                pack: cfg.sound_pack,
                                cue,
                                volume: cfg.volume,
                            });
                        }
                    });
                });
            });
        }
        if let Some(message) = preview {
            self.send_to_host(message);
        }
        changed
    }

    fn engine_settings(&mut self, ui: &mut egui::Ui) -> bool {
        let mut config_changed = false;
        ui.label(RichText::new("Engine mode").font(bold(18.0)));
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.label(RichText::new("Engine Behavior").color(TEXT_SECONDARY));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .selectable_label(
                        self.state.config.idle_mode == IdleMode::OnDemand,
                        "On-Demand",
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
            "Start OBS when a game enters fullscreen.",
            &mut self.state.config.on_demand.auto_wake_on_fullscreen_game,
        ) {
            config_changed = true;
        }

        ui.horizontal(|ui| {
            ui.label(RichText::new("Standby Idle Timeout").color(TEXT_SECONDARY));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let mut secs = self.state.config.on_demand.standby_timeout_secs as u32;
                let resp = ui.add(Slider::new(&mut secs, 0..=600).suffix(" s").step_by(15.0));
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

        ui.separator();
        ui.label(RichText::new("OBS connection").font(bold(18.0)));
        let obs = &self.state.config.backend.obs;
        ui.colored_label(
            TEXT_SECONDARY,
            format!(
                "Profile {}  ·  {}:{}",
                obs.profile, obs.ws_host, obs.ws_port
            ),
        );
        if !self.state.obs_missing_items.is_empty() {
            ui.colored_label(ACCENT_AMBER, self.state.obs_missing_items.join(", "));
        }
        if setting_toggle_row(
            ui,
            "Reconnect automatically",
            "Retry if Flare loses its connection to OBS.",
            &mut self.state.config.backend.obs.auto_reconnect,
        ) {
            config_changed = true;
        }

        if setting_toggle_row(
            ui,
            "Launch OBS in the background",
            "Start OBS minimized to tray automatically when needed",
            &mut self.state.config.backend.obs.auto_launch,
        ) {
            config_changed = true;
        }

        if setting_toggle_row(
            ui,
            "Start replay buffer automatically",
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

        config_changed
    }

    fn screenshots_settings(&mut self, ui: &mut egui::Ui) -> bool {
        let mut config_changed = false;
        ui.label(RichText::new("Screenshots").font(bold(18.0)).strong());
        ui.add_space(6.0);

        if setting_toggle_row(
            ui,
            "Native HDR and SDR screenshots",
            "Capture the active display with Windows. Turn off to use the OBS scene.",
            &mut self.state.config.screenshots.native_hdr_avif,
        ) {
            config_changed = true;
        }

        let native = self.state.config.screenshots.native_hdr_avif;
        config_changed |= setting_toggle_row(
            ui,
            "True Lossless",
            if native {
                "Keep every RGB value. Save SDR as PNG and HDR as OpenEXR, with no size limit."
            } else {
                "Keep the original OBS PNG at any size. Select native capture for HDR OpenEXR."
            },
            &mut self.state.config.screenshots.true_lossless,
        );
        let lossless = self.state.config.screenshots.true_lossless;
        if !lossless {
            config_changed |= self.avif_settings(ui);
        } else if native {
            ui.label(RichText::new("Files can be large. HDR requires an EXR viewer. If capture fails, Flare reports an error and skips SDR and OBS fallbacks.").size(12.5).color(TEXT_SECONDARY));
        }
        if native {
            config_changed |= setting_toggle_row(
                ui,
                "Include Mouse Cursor",
                "Show the cursor in native screenshots.",
                &mut self.state.config.screenshots.capture_cursor,
            );
            if !lossless {
                config_changed |= setting_toggle_row(
                    ui,
                    "Use OBS if native capture fails",
                    "OBS saves PNG when it fits. Larger screenshots are converted to SDR AVIF.",
                    &mut self.state.config.screenshots.fallback_to_backend,
                );
            }
        }
        config_changed
    }

    fn avif_settings(&mut self, ui: &mut egui::Ui) -> bool {
        let mut config_changed = false;
        if setting_toggle_row(
            ui,
            "GPU color conversion (experimental)",
            "Convert native screenshots with Direct3D 11. Falls back to CPU conversion if unavailable.",
            &mut self.state.config.screenshots.gpu_color_conversion,
        ) {
            config_changed = true;
        }

        if setting_toggle_row(
            ui,
            "Fast AVIF encoding",
            "Use libaom when available. Keeps full color detail at 4:4:4.",
            &mut self.state.config.screenshots.prefer_libaom,
        ) {
            config_changed = true;
        }

        ui.horizontal(|ui| {
            ui.label(RichText::new("File size limit").color(TEXT_SECONDARY));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let resp = ui.add(
                    Slider::new(
                        &mut self.state.config.screenshots.max_size_mb,
                        1..=ScreenshotConfig::MAX_SIZE_MB,
                    )
                    .suffix(" MB"),
                );
                if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                    config_changed = true;
                }
            });
        });
        ui.label(RichText::new("Flare reduces quality only when needed to stay under the limit. Resolution stays the same.").size(12.5).color(TEXT_SECONDARY));

        ui.horizontal(|ui| {
            ui.label(RichText::new("Maximum AVIF quality").color(TEXT_SECONDARY));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let resp = ui.add(Slider::new(
                    &mut self.state.config.screenshots.quality,
                    1..=100,
                ));
                if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                    config_changed = true;
                }
            });
        });

        ui.horizontal(|ui| {
            ui.label(RichText::new("AV1 speed (10 = fastest)").color(TEXT_SECONDARY));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let resp = ui.add(Slider::new(
                    &mut self.state.config.screenshots.speed,
                    1..=10,
                ));
                if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                    config_changed = true;
                }
            });
        });

        ui.label(RichText::new("Chroma Subsampling").color(TEXT_SECONDARY));
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(
                    self.state.config.screenshots.chroma_subsampling == ChromaSubsampling::Cs444,
                    "4:4:4 (Best Quality)",
                )
                .clicked()
            {
                self.state.config.screenshots.chroma_subsampling = ChromaSubsampling::Cs444;
                config_changed = true;
            }
            if ui
                .selectable_label(
                    self.state.config.screenshots.chroma_subsampling == ChromaSubsampling::Cs420,
                    "4:2:0 (Smaller / Universal)",
                )
                .clicked()
            {
                self.state.config.screenshots.chroma_subsampling = ChromaSubsampling::Cs420;
                config_changed = true;
            }
        });

        config_changed
    }

    fn video_settings(&mut self, ui: &mut egui::Ui) -> bool {
        let mut config_changed = false;
        ui.label(RichText::new("Video & replay").font(bold(18.0)).strong());
        ui.horizontal_wrapped(|ui| {
            if ui.button("Set up or reset OBS…").clicked() {
                self.trigger(SimpleDashboardAction::RunBackendSetup);
            }
            if ui.button("Open config.toml").clicked() {
                self.trigger(SimpleDashboardAction::OpenConfigFile);
            }
        });
        ui.add_space(8.0);

        if matches!(self.state.status, BackendStatus::Ready { .. }) {
            let mode = match self.state.video_hdr {
                Some(true) => "10-bit HDR (Rec. 2100 PQ)",
                Some(false) => "8-bit SDR (Rec. 709)",
                None => "Unknown",
            };
            let mismatch = self.state.video_hdr == Some(!self.state.display.hdr_enabled);
            ui.colored_label(
                if mismatch {
                    ACCENT_AMBER
                } else {
                    TEXT_SECONDARY
                },
                format!(
                    "OBS video: {mode}{}",
                    if mismatch {
                        " · Display mode differs"
                    } else {
                        ""
                    }
                ),
            );
        }
        let obs = &mut self.state.config.backend.obs;
        use crate::config::CaptureMethod;
        ui.add_space(8.);
        ui.label(RichText::new("Capture method").size(13.5).strong());
        ui.add_enabled_ui(
            crate::backend::obs_setup::uses_local_flare_profile(obs),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (method, title) in [
                        (CaptureMethod::Windows, "Windows Graphics Capture"),
                        (CaptureMethod::Dxgi, "Desktop Duplication (DXGI)"),
                        (CaptureMethod::Game, "Game + display fallback"),
                    ] {
                        config_changed |= ui
                            .selectable_value(&mut obs.capture_method, method, title)
                            .changed();
                    }
                });
            },
        );
        if obs.capture_method == CaptureMethod::Game {
            ui.colored_label(ACCENT_AMBER, "OBS tries fullscreen games at the recording frame rate. Your desktop can appear when a game is unavailable.");
        }
        ui.label(RichText::new("Applies on the next FlareCapture engine start. Save your replay before restarting. Check Health for the active source.").size(12.).color(TEXT_SECONDARY));
        ui.add_space(10.);
        use crate::config::{AmdPreset, VIDEO_FRAME_RATES};
        let current_rb = obs.replay_buffer_seconds;
        ui.add_enabled_ui(crate::backend::obs_setup::uses_local_flare_profile(obs), |ui| {
            ui.label(RichText::new("Recording & replay frame rate").size(13.5).strong());
            ui.horizontal_wrapped(|ui| {
                for fps in VIDEO_FRAME_RATES {
                    config_changed |= ui.selectable_value(&mut obs.video_fps, fps, format!("{fps} FPS")).changed();
                }
            });
            let budget = 1000. / f64::from(obs.video_fps);
            ui.label(RichText::new(format!("{budget:.2} ms per frame. Higher rates increase GPU and storage demand. Use Health to compare with 60 FPS.")).size(12.).color(TEXT_SECONDARY));
            if self.profile.amd {
                ui.add_space(6.);
                ui.label(RichText::new("AMD encoder preset").size(13.5).strong());
                ui.horizontal_wrapped(|ui| {
                    for (preset,label) in [(AmdPreset::Quality,"Quality"),(AmdPreset::Balanced,"Balanced")] {
                        let selected = obs.amd_preset.or(self.profile.preset) == Some(preset);
                        if ui.selectable_label(selected,label).clicked() && !selected {
                            obs.amd_preset = Some(preset);
                            config_changed = true;
                        }
                    }
                });
                ui.label(RichText::new("Start with Quality. Try Balanced if encoding skips frames. Both keep pre-analysis off.").size(12.).color(TEXT_SECONDARY));
            }
            if matches!(self.state.status, BackendStatus::Ready {replay_active:true,..}) {
                ui.colored_label(ACCENT_AMBER,"Save any clip you want to keep first. Changing frame rate or preset resets replay history.");
            }
        });
        ui.add_space(10.);
        ui.label(RichText::new("Video quality").size(13.5).strong());
        ui.add_space(4.0);
        ui.columns(VIDEO_PRESETS.len(), |cols| {
            for (col, (label, quality)) in cols.iter_mut().zip(VIDEO_PRESETS) {
                let selected = obs.video_cqp == quality;
                let text = RichText::new(label).strong().color(if selected {
                    BG_BASE
                } else {
                    TEXT_PRIMARY
                });
                let button = Button::new(text)
                    .fill(if selected { ACCENT_FLARE } else { BG_ELEVATED })
                    .stroke(Stroke::new(
                        1.0,
                        if selected {
                            ACCENT_FLARE
                        } else {
                            BORDER_SUBTLE
                        },
                    ))
                    .corner_radius(6);
                if col
                    .add_sized([col.available_width(), 34.0], button)
                    .clicked()
                    && (!selected || matches!(self.state.video_update, VideoUpdate::Failed(_)))
                {
                    obs.video_cqp = quality;
                    config_changed = true;
                }
            }
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let response = ui.add(Slider::new(&mut obs.video_cqp, 1..=51).text("Custom CQP"));
            if response.drag_stopped() || (response.changed() && !response.dragged()) {
                config_changed = true;
            }
            if matches!(self.state.video_update, VideoUpdate::Failed(_))
                && ui.button("Retry").clicked()
            {
                config_changed = true;
            }
        });
        ui.label(RichText::new("Lower values preserve more detail and use more space. File size varies with motion.")
            .size(12.0).color(TEXT_SECONDARY));
        let (hint, color) = match &self.state.video_update {
                    VideoUpdate::Failed(reason) => (format!("Could not apply video settings. {reason}"), ACCENT_RED),
                    VideoUpdate::AfterReplaySave => ("Waiting for the replay save to finish.".into(), ACCENT_AMBER),
                    VideoUpdate::AfterRecording => ("Queued until recording stops. An active replay buffer will start fresh.".into(), ACCENT_AMBER),
                    VideoUpdate::OnConnect => ("Saved for the next capture engine connection.".into(), TEXT_SECONDARY),
                    VideoUpdate::Current => match self.state.status {
                        BackendStatus::Ready { recording_active: true, .. } => ("Changes wait for recording to stop, then reset any active replay buffer.".into(), ACCENT_AMBER),
                        BackendStatus::Ready { replay_active: true, .. } => ("Changes apply now and clear unsaved replay history. Save any clip you want to keep first.".into(), ACCENT_AMBER),
                        BackendStatus::Ready { .. } => ("Changes apply to the next recording or replay. Replay stays paused.".into(), TEXT_SECONDARY),
                        _ => ("Changes apply when the capture engine connects.".into(), TEXT_SECONDARY),
                    },
                };
        ui.label(RichText::new(hint).size(13.0).color(color));
        ui.add_space(10.0);

        // Duration, memory and quality are applied in one replay update.
        let ram_cap_mb = recommended_replay_buffer_ram_mb(current_rb, obs.video_cqp, obs.video_fps);
        let ram_label = if ram_cap_mb >= 1024 {
            format!("{:.1} GiB", ram_cap_mb as f64 / 1024.0)
        } else {
            format!("{ram_cap_mb} MiB")
        };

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
                    "Up to {ram_label} of RAM. Busy scenes can shorten the replay if it reaches this limit."
                ))
                .size(13.0)
                .color(TEXT_SECONDARY),
            );
        });
        ui.horizontal_wrapped(|ui| {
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
                let selected = self.state.config.backend.obs.replay_buffer_seconds == secs;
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
            "Match display HDR mode",
            "Restart Flare-managed OBS when Windows HDR changes. This clears replay history and waits for recordings to finish.",
            &mut self.state.config.backend.obs.auto_match_display_hdr,
        ) {
            config_changed = true;
        }

        config_changed
    }
}
