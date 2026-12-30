use super::*;
use crate::backend::obs::CaptureHealth;
use obws::responses::general::Stats;

const INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Monitor {
    pub(super) request: Option<Instant>,
    sample: Option<CaptureHealth>,
    received: Option<Instant>,
    previous: Option<Stats>,
    baseline: Option<(Instant, Stats)>,
}

#[derive(Debug, PartialEq)]
struct Loss {
    skipped: u32,
    total: u32,
}

impl Loss {
    fn delta(&self, prior: &Self) -> Option<Self> {
        Some(Self {
            skipped: self.skipped.checked_sub(prior.skipped)?,
            total: self.total.checked_sub(prior.total)?,
        })
    }

    fn label(&self) -> String {
        if self.total == 0 {
            return "—".into();
        }
        let pct = self.skipped as f64 * 100. / self.total as f64;
        format!("{} / {}    {pct:.2}%", self.skipped, self.total)
    }
}

fn counts(s: &Stats) -> [Loss; 2] {
    [
        Loss {
            skipped: s.render_skipped_frames,
            total: s.render_total_frames,
        },
        Loss {
            skipped: s.output_skipped_frames,
            total: s.output_total_frames,
        },
    ]
}

fn since(now: &Stats, old: &Stats) -> Option<[Loss; 2]> {
    let [a, b] = counts(now);
    let [c, d] = counts(old);
    Some([a.delta(&c)?, b.delta(&d)?])
}

impl Monitor {
    pub(super) fn receive(&mut self, sample: Option<CaptureHealth>) {
        if let (Some(last), Some(current)) = (&self.sample, &sample)
            && (last.video != current.video
                || last.cqp != current.cqp
                || last.encoder != current.encoder)
        {
            self.baseline = None;
            self.sample = None;
        }
        self.previous = self
            .sample
            .take()
            .filter(|last| {
                self.received.is_some_and(|at| at.elapsed() < INTERVAL * 2)
                    && sample
                        .as_ref()
                        .is_some_and(|s| since(&s.stats, &last.stats).is_some())
            })
            .map(|s| s.stats);
        if let (Some(s), Some((_, old))) = (&sample, &self.baseline)
            && since(&s.stats, old).is_none()
        {
            self.baseline = None;
        }
        self.sample = sample;
        self.received = Some(Instant::now());
    }
}

impl FlareDashboardApp {
    pub(super) fn render_health(&mut self, ui: &mut egui::Ui) {
        if ui.input(|i| i.viewport().minimized == Some(true)) {
            return;
        }
        ui.label(RichText::new("Capture health").font(bold(24.)));
        ui.add_space(8.);
        let BackendStatus::Ready {
            replay_active,
            recording_active,
        } = self.state.status
        else {
            ui.colored_label(
                TEXT_SECONDARY,
                "Start the capture engine to see live OBS statistics.",
            );
            return;
        };
        let remaining = self
            .health
            .request
            .map_or(Duration::ZERO, |at| INTERVAL.saturating_sub(at.elapsed()));
        if remaining.is_zero() {
            self.health.request = Some(Instant::now());
            self.trigger(SimpleDashboardAction::RefreshHealth);
            ui.ctx().request_repaint_after(INTERVAL);
        } else {
            ui.ctx().request_repaint_after(remaining);
        }
        let h = &mut self.health;
        let Some(s) = &h.sample else {
            ui.label(if h.received.is_some() {
                "OBS statistics unavailable. Retrying…"
            } else {
                "Reading OBS statistics…"
            });
            return;
        };
        if h.received.is_some_and(|at| at.elapsed() > INTERVAL * 2) {
            ui.label("Refreshing OBS statistics…");
            return;
        }
        let stats = &s.stats;
        let fps = s.video.fps_numerator as f64 / s.video.fps_denominator.max(1) as f64;
        let recent = h.previous.as_ref().and_then(|prev| since(stats, prev));
        let (status, color) = match &recent {
            _ if !recording_active && !replay_active => ("Output idle", TEXT_SECONDARY),
            Some([r, e]) if r.skipped > 0 || e.skipped > 0 => ("Frames skipped", ACCENT_AMBER),
            Some([r, e]) if r.total > 0 && e.total > 0 && stats.active_fps >= fps * 0.98 => {
                ("On pace", ACCENT_GREEN)
            }
            Some([r, _]) if r.total > 0 && stats.active_fps < fps * 0.98 => {
                ("Below target", ACCENT_AMBER)
            }
            _ => ("Measuring…", TEXT_SECONDARY),
        };
        ScrollArea::vertical().auto_shrink([false,false]).show(ui, |ui| {
            card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("{:.1} FPS",stats.active_fps)).font(bold(24.)));
                    ui.colored_label(TEXT_SECONDARY, format!("OBS  /  {fps:.2} target"));
                    ui.label(RichText::new(status).strong().color(color));
                });
                ui.add_space(5.);
                let ms = stats.average_frame_render_time;
                let budget = 1000. / fps.max(1.);
                ui.label(format!("Average render time   {ms:.2} ms    /    {budget:.2} ms per frame"));
                ui.add(egui::ProgressBar::new((ms/budget).clamp(0.,1.) as f32).desired_height(5.).fill(ACCENT_FLARE));
                ui.add_space(6.);
                ui.colored_label(TEXT_SECONDARY, "OBS measures capture performance here. Game FPS and input latency are unavailable.");
            });
            ui.add_space(10.);
            card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Skipped frames").font(bold(17.)));
                    if ui.button("Set baseline").on_hover_text("Compare against this sample after playing. OBS counters keep running while this tab is closed.").clicked() {
                        h.baseline = Some((h.received.unwrap_or_else(Instant::now),stats.clone()));
                    }
                });
                ui.add_space(6.);
                ui.columns(2, |cols| {
                    for (i,col) in cols.iter_mut().enumerate() {
                        col.label(RichText::new(["Rendering lag","Encoding lag"][i]).strong());
                        let mut row = |name:&str, loss:Option<&Loss>| {
                            col.colored_label(TEXT_SECONDARY,name);
                            col.colored_label(if loss.is_some_and(|l| l.skipped>0) {ACCENT_AMBER} else {TEXT_PRIMARY},
                                loss.map_or_else(|| "—".into(), Loss::label));
                            col.add_space(4.);
                        };
                        row("Last sample",recent.as_ref().map(|v| &v[i]));
                        if let Some((at,old)) = &h.baseline {
                            let seconds = h.received.unwrap_or(*at).saturating_duration_since(*at).as_secs();
                            row(&format!("Since baseline · {seconds}s"),since(stats,old).as_ref().map(|v| &v[i]));
                        }
                        row("OBS total",Some(&counts(stats)[i]));
                    }
                });
                ui.colored_label(TEXT_SECONDARY, "Set a baseline, play a busy scene, then return here. The two counters can overlap.");
            });
            ui.add_space(10.);
            card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Capture details").font(bold(17.)));
                ui.label(s.source.as_deref().unwrap_or("Source unverified"));
                let mode = match s.hdr { Some(true) => "10-bit HDR · PQ", Some(false) => "SDR", None => "Color unknown" };
                ui.label(format!("{} × {}   ·   {mode}",s.video.output_width,s.video.output_height));
                let qp = s.cqp.zip(s.encoder.as_deref()).map(|(v,id)| {
                    format!("   ·   {} {v}", crate::backend::obs_setup::quality_mode(id))
                }).unwrap_or_default();
                let encoder = match s.encoder.as_deref() {
                    Some("av1_texture_amf") => "AMD AV1",
                    Some("h265_texture_amf") => "AMD HEVC",
                    Some("h264_texture_amf") => "AMD H.264",
                    Some("obs_nvenc_av1_tex" | "jim_av1_nvenc") => "NVIDIA NVENC AV1",
                    Some("obs_nvenc_hevc_tex" | "jim_hevc_nvenc") => "NVIDIA NVENC HEVC",
                    Some("obs_nvenc_h264_tex" | "jim_nvenc") => "NVIDIA NVENC H.264",
                    Some("obs_qsv11_av1") => "Intel Quick Sync AV1",
                    Some("obs_qsv11_hevc") => "Intel Quick Sync HEVC",
                    Some("obs_x264") => "Software x264",
                    Some(id) => id,
                    None => "OBS encoder unverified",
                };
                let preset = match self.profile.preset.filter(|_| s.encoder.as_deref().is_some_and(|id|id.ends_with("_texture_amf"))) {
                    Some(crate::config::AmdPreset::Quality) => "   ·   Quality",
                    Some(crate::config::AmdPreset::Balanced) => "   ·   Balanced",
                    None => "",
                };
                ui.label(format!("{encoder}{qp}{preset}")).on_hover_text(s.encoder.as_deref().unwrap_or_default());
                let cap = s.replay_limit_mb.map(|v| format!("   ·   Replay limit {v} MB")).unwrap_or_default();
                ui.label(format!("OBS memory {:.0} MB{cap}",stats.memory_usage));
                ui.colored_label(TEXT_SECONDARY, "Memory covers the entire OBS process. Live readings refresh every two seconds while visible.");
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn changing_rate_starts_a_fresh_comparison() {
        let mut monitor = Monitor::default();
        let mut health = CaptureHealth::default();
        health.video.fps_numerator = 60;
        monitor.receive(Some(health.clone()));
        monitor.baseline = Some((Instant::now(), health.stats.clone()));
        health.video.fps_numerator = 120;
        monitor.receive(Some(health));
        assert!(monitor.baseline.is_none() && monitor.previous.is_none());
    }

    #[test]
    fn deltas_remain_separate_and_handle_resets() {
        let first = Stats {
            render_total_frames: 100,
            output_total_frames: 90,
            ..Default::default()
        };
        let last = Stats {
            render_total_frames: 200,
            output_total_frames: 190,
            render_skipped_frames: 1,
            output_skipped_frames: 2,
            ..Default::default()
        };
        let [r, e] = since(&last, &first).unwrap();
        assert_eq!(r.label(), "1 / 100    1.00%");
        assert_eq!(e.label(), "2 / 100    2.00%");
        assert!(since(&first, &last).is_none());
        assert_eq!(since(&first, &first).unwrap()[0].label(), "—");
    }
}
