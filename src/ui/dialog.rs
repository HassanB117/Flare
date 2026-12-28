//! Short-lived themed windows. The tray process never owns a graphics context.
use super::theme::*;
use crate::backend::obs_setup::{SetupPlan, setup_summary};
use anyhow::{Result, ensure};
use eframe::egui::{
    self, Align, Align2, Button, Frame, Layout, Margin, RichText, Sense, Stroke, ViewportCommand,
    pos2, vec2,
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Write},
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_YESNO,
    MessageBoxW,
};
use windows::core::PCWSTR;

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Setup,
    Success,
    Info,
    Error,
}

#[derive(Serialize, Deserialize)]
struct Dialog {
    kind: Kind,
    title: String,
    message: String,
    rows: Vec<(String, String)>,
    warning: Option<String>,
}

pub fn confirm_setup(plan: &SetupPlan) -> bool {
    let message = if plan.audio_plugin_only {
        "Flare will install the OBS audio plugin so you can hear capture sounds without recording them.".into()
    } else {
        format!(
            "Flare will configure the “{}” profile and “{}” scene collection.",
            plan.profile_name, plan.collection_name
        )
    };
    let warning = if plan.obs_currently_running && !plan.ws_existing_enabled {
        Some("Close OBS before continuing so Flare can enable WebSocket.".into())
    } else if plan.obs_currently_running && plan.install_audio_plugin {
        Some("Restart OBS after setup to load the audio plugin.".into())
    } else {
        None
    };
    Dialog {
        kind: Kind::Setup,
        title: "One-click OBS setup".into(),
        message,
        rows: setup_summary(plan),
        warning,
    }
    .show()
}

pub fn setup_complete(plan: &SetupPlan) {
    Dialog{
        kind:Kind::Success,
        title:"OBS setup complete".into(),
        message:if plan.install_audio_plugin {
            format!("The “{}” profile is ready and the audio plugin is installed. If OBS is running, restart it to load the plugin.",plan.profile_name)
        } else {
            format!("The “{}” profile is ready. If OBS was already running, put the engine in standby and wake it again to load the changes.",plan.profile_name)
        },
        rows:setup_summary(plan).into_iter().take(5).collect(),
        warning:None,
    }.show();
}

pub fn show_info(title: &str, body: &str) {
    Dialog::notice(Kind::Info, title, body).show();
}
pub fn show_error(title: &str, body: &str) {
    Dialog::notice(Kind::Error, title, body).show();
}

impl Dialog {
    fn notice(kind: Kind, title: &str, body: &str) -> Self {
        let title = title.strip_prefix("Flare — ").unwrap_or(title);
        Self {
            kind,
            title: if title == "Flare" {
                "Flare is running"
            } else {
                title
            }
            .into(),
            message: body.into(),
            rows: vec![],
            warning: None,
        }
    }

    fn show(&self) -> bool {
        match self.launch() {
            Ok(result) => result,
            Err(err) => {
                tracing::warn!(error=%err,"Could not display Flare dialog");
                self.fallback()
            }
        }
    }

    fn launch(&self) -> Result<bool> {
        let payload = serde_json::to_vec(self)?;
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--dialog")
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let sent = child.stdin.take().unwrap().write_all(&payload);
        let result = child.wait_with_output()?;
        sent?;
        ensure!(
            result.status.success(),
            "Dialog exited with {}",
            result.status
        );
        Ok(result.stdout == b"confirmed")
    }

    // Keep setup and startup errors usable even when the graphics driver fails.
    fn fallback(&self) -> bool {
        let mut body = self.message.clone();
        for (key, value) in &self.rows {
            body.push_str(&format!("\n\n{key}    {value}"));
        }
        if let Some(warning) = &self.warning {
            body.push_str(&format!("\n\n{warning}"));
        }
        let style = match self.kind {
            Kind::Setup => {
                body.push_str("\n\nSet up OBS now?");
                MB_YESNO | MB_ICONQUESTION
            }
            Kind::Error => MB_OK | MB_ICONERROR,
            _ => MB_OK | MB_ICONINFORMATION,
        };
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
        let heading = wide(&format!("Flare — {}", self.title));
        let text = wide(&body);
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(text.as_ptr()),
                PCWSTR(heading.as_ptr()),
                style | MB_SETFOREGROUND,
            ) == IDYES
        }
    }
}

struct DialogWindow {
    dialog: Dialog,
    confirmed: Arc<AtomicBool>,
}

pub fn run_dialog_process() -> Result<()> {
    let dialog: Dialog = serde_json::from_reader(io::stdin().lock())?;
    let confirmed = Arc::new(AtomicBool::new(false));
    let preview = DialogWindow {
        dialog,
        confirmed: confirmed.clone(),
    };
    let height = if preview.dialog.rows.is_empty() {
        if preview.dialog.message.len() > 140 {
            340.
        } else {
            242.
        }
    } else if preview.dialog.warning.is_some() {
        538.
    } else {
        if preview.dialog.kind == Kind::Success {
            460.
        } else {
            494.
        }
    };
    let viewport = egui::ViewportBuilder::default()
        .with_title(format!("Flare — {}", preview.dialog.title))
        .with_icon(Arc::new(build_window_icon()))
        .with_decorations(false)
        .with_resizable(false)
        .with_inner_size([556., height])
        .with_clamp_size_to_monitor_size(true)
        .with_active(true);
    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "Flare",
        options,
        Box::new(move |cc| {
            apply_flare_theme(&cc.egui_ctx);
            Ok(Box::new(preview))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    if confirmed.load(Ordering::Relaxed) {
        io::stdout().write_all(b"confirmed")?;
    }
    Ok(())
}

impl eframe::App for DialogWindow {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let dialog = &self.dialog;
        let setup = dialog.kind == Kind::Setup;
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        egui::Panel::top("title")
            .exact_size(50.)
            .frame(Frame::new().fill(BG_TOPBAR))
            .show(ui, |ui| {
                let r = ui.max_rect();
                let y = r.center().y;
                let close = egui::Rect::from_center_size(pos2(r.right() - 25., y), vec2(38., 32.));
                let drag = ui.interact(
                    r.with_max_x(close.left()),
                    ui.scope_id().with("drag"),
                    Sense::drag(),
                );
                if drag.drag_started_by(egui::PointerButton::Primary) {
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }
                let p = ui.painter();
                flame(p, pos2(27., y), 25.);
                p.text(
                    pos2(47., y),
                    Align2::LEFT_CENTER,
                    "Flare",
                    bold(18.),
                    TEXT_PRIMARY,
                );
                p.hline(r.x_range(), r.bottom(), Stroke::new(1., BORDER_SUBTLE));
                let x = ui.interact(close, ui.scope_id().with("close"), Sense::click());
                if x.hovered() {
                    p.rect_filled(close, 6, BG_ELEVATED);
                }
                icon(p, close.center(), "\u{e8bb}", 12., TEXT_PRIMARY);
                if x.clicked() {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            });
        egui::Panel::bottom("actions")
            .exact_size(74.)
            .frame(
                Frame::new()
                    .fill(BG_BASE)
                    .inner_margin(Margin::symmetric(24, 17)),
            )
            .show(ui, |ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let next = if setup { "Set up OBS" } else { "Done" };
                    let primary = Button::new(RichText::new(next).font(bold(15.)).color(BG_BASE))
                        .fill(ACCENT_FLARE)
                        .stroke(Stroke::NONE);
                    if ui.add_sized([122., 38.], primary).clicked() {
                        self.confirmed.store(setup, Ordering::Relaxed);
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                    if setup && ui.add_sized([96., 38.], Button::new("Cancel")).clicked() {
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                });
            });
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_BASE).inner_margin(Margin {
                left: 24,
                right: 24,
                top: 18,
                bottom: 0,
            }))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if matches!(dialog.kind, Kind::Success | Kind::Error) {
                                let (r, _) = ui.allocate_exact_size(vec2(12., 15.), Sense::hover());
                                ui.painter().circle_filled(
                                    r.center(),
                                    5.,
                                    if dialog.kind == Kind::Success {
                                        ACCENT_GREEN
                                    } else {
                                        ACCENT_RED
                                    },
                                );
                            }
                            ui.label(RichText::new(&dialog.title).font(bold(25.)));
                        });
                        ui.label(
                            RichText::new(&dialog.message)
                                .font(font(15.))
                                .color(TEXT_SECONDARY),
                        );
                        if let Some(warning) = &dialog.warning {
                            ui.label(RichText::new(warning).font(bold(14.)).color(ACCENT_AMBER));
                        }
                        if !dialog.rows.is_empty() {
                            ui.add_space(6.);
                            Frame::new()
                                .fill(BG_CARD)
                                .stroke(Stroke::new(1., BORDER_SUBTLE))
                                .corner_radius(10)
                                .inner_margin(Margin::symmetric(16, 13))
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 6.;
                                    for (i, (name, value)) in dialog.rows.iter().enumerate() {
                                        if i > 0 {
                                            ui.separator();
                                        }
                                        ui.horizontal_top(|ui| {
                                            ui.allocate_ui_with_layout(
                                                vec2(124., 21.),
                                                Layout::left_to_right(Align::Center),
                                                |ui| {
                                                    ui.set_width(124.);
                                                    ui.colored_label(TEXT_SECONDARY, name);
                                                },
                                            );
                                            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                                                ui.label(
                                                    RichText::new(value)
                                                        .font(bold(14.))
                                                        .color(TEXT_PRIMARY),
                                                );
                                            });
                                        });
                                    }
                                });
                        }
                    });
            });
    }
}
