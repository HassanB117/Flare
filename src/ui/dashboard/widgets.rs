use super::*;
use egui::{Align2, FontId, Painter, Rect, pos2, vec2};

pub(super) fn clipped_text(p: &Painter, rect: Rect, text: &str, font: FontId, color: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, color);
    job.wrap.max_width = rect.width();
    job.wrap.max_rows = 1;
    let g = p.layout_job(job);
    p.galley(rect.left_center() - vec2(0., g.size().y / 2.), g, color);
}

pub(super) fn interaction(
    ui: &mut egui::Ui,
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
) -> egui::Response {
    let r = ui
        .interact(rect, ui.scope_id().with(id), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    if r.is_pointer_button_down_on() || r.has_focus() || r.hovered() {
        ui.painter().rect_filled(
            rect,
            7,
            if r.is_pointer_button_down_on() {
                BORDER_SUBTLE
            } else {
                BG_ELEVATED
            },
        );
    }
    r
}

impl FlareDashboardApp {
    pub(super) fn render_top_bar(&mut self, ui: &mut egui::Ui) {
        let compact = ui.available_width() < 760.;
        egui::Panel::top("title")
            .frame(Frame::new().fill(BG_TOPBAR))
            .exact_size(if compact { 92. } else { 52. })
            .show(ui, |ui| {
                let rect = ui.max_rect();
                let y = rect.top() + 26.;
                let p = ui.painter().clone();
                p.hline(
                    rect.x_range(),
                    rect.bottom(),
                    Stroke::new(1., BORDER_SUBTLE),
                );
                let maximized = ui
                    .ctx()
                    .input(|i| i.viewport().maximized.unwrap_or_default());
                let drag = ui.interact(
                    rect,
                    ui.scope_id().with("move-window"),
                    Sense::click_and_drag(),
                );
                if drag.double_clicked() {
                    ui.ctx()
                        .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
                } else if drag.drag_started_by(egui::PointerButton::Primary) {
                    ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
                }
                let x = rect.left() + 20.;
                flame(&p, pos2(x + 10., y), 28.);
                p.text(
                    pos2(x + 31., y),
                    Align2::LEFT_CENTER,
                    "Flare",
                    bold(21.),
                    TEXT_PRIMARY,
                );
                let mut left = if compact { x } else { x + 112. };
                let tab_y = if compact { rect.bottom() - 22. } else { y };
                for (tab, label) in [
                    (Tab::Home, "Home"),
                    (Tab::Captures, "Library"),
                    (Tab::Health, "Health"),
                    (Tab::Hotkeys, "Hotkeys"),
                    (Tab::Settings, "Settings"),
                ] {
                    let w = p
                        .layout_no_wrap(label.into(), bold(15.), TEXT_PRIMARY)
                        .size()
                        .x;
                    let width = if compact {
                        (rect.width() - 40.) / 5.
                    } else {
                        w + 26.
                    };
                    let r = Rect::from_min_size(pos2(left, tab_y - 19.), vec2(width, 38.));
                    if interaction(ui, r, label, label).clicked() && self.tab != tab {
                        self.tab = tab;
                        self.recording_hotkey = None;
                        self.banner_message = None;
                        if tab == Tab::Captures {
                            self.library.refresh();
                        }
                    }
                    let active = self.tab == tab;
                    p.text(
                        r.center(),
                        Align2::CENTER_CENTER,
                        label,
                        bold(15.),
                        if active { TEXT_PRIMARY } else { TEXT_SECONDARY },
                    );
                    if active {
                        p.rect_filled(
                            Rect::from_center_size(
                                pos2(r.center().x, rect.bottom() - 2.),
                                vec2(w, 3.),
                            ),
                            1,
                            ACCENT_FLARE,
                        );
                    }
                    left = r.right() + if compact { 0. } else { 10. };
                }
                for (i, (name, glyph, cmd)) in [
                    ("Close", "\u{e8bb}", ViewportCommand::Close),
                    (
                        "Maximize or restore",
                        if maximized { "\u{e923}" } else { "\u{e922}" },
                        ViewportCommand::Maximized(!maximized),
                    ),
                    ("Minimize", "\u{e921}", ViewportCommand::Minimized(true)),
                ]
                .into_iter()
                .enumerate()
                {
                    let r = Rect::from_center_size(
                        pos2(rect.right() - 24. - i as f32 * 46., y),
                        vec2(44., 36.),
                    );
                    let response = interaction(ui, r, name, name);
                    if i == 0 && response.hovered() {
                        p.rect_filled(r, 6, Color32::from_rgb(197, 38, 54));
                    }
                    icon(&p, r.center(), glyph, 11., TEXT_PRIMARY);
                    if response.clicked() {
                        ui.ctx().send_viewport_cmd(cmd);
                    }
                }
            });
    }
}

// A borderless viewport needs explicit native edge and corner drags.
pub(super) fn resize_edges(ctx: &egui::Context) {
    use egui::{CursorIcon as C, ResizeDirection as D};
    let Some(pt) = ctx.pointer_hover_pos() else {
        return;
    };
    if ctx.input(|i| i.viewport().maximized.unwrap_or_default()) {
        return;
    }
    let inner = ctx.content_rect().shrink(5.);
    let (d, c) = match (
        pt.x < inner.left(),
        pt.x > inner.right(),
        pt.y < inner.top(),
        pt.y > inner.bottom(),
    ) {
        (true, _, true, _) => (D::NorthWest, C::ResizeNwSe),
        (true, _, _, true) => (D::SouthWest, C::ResizeNeSw),
        (_, true, true, _) => (D::NorthEast, C::ResizeNeSw),
        (_, true, _, true) => (D::SouthEast, C::ResizeNwSe),
        (true, _, _, _) => (D::West, C::ResizeHorizontal),
        (_, true, _, _) => (D::East, C::ResizeHorizontal),
        (_, _, true, _) => (D::North, C::ResizeVertical),
        (_, _, _, true) => (D::South, C::ResizeVertical),
        _ => return,
    };
    ctx.set_cursor_icon(c);
    if ctx.input(|i| i.pointer.primary_pressed()) {
        ctx.send_viewport_cmd(ViewportCommand::BeginResize(d));
    }
}
