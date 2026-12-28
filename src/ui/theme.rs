//! Shared typography, palette and flame for Flare's windows and shell UI.
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontData, FontFamily, FontId, Painter, Pos2, Stroke, Vec2,
};
use std::sync::Arc;

pub const FLAME: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/flame.rgba"));
pub const IDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/idle.rgba"));
pub const RECORDING: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/recording.rgba"));

pub fn build_window_icon() -> egui::IconData {
    egui::IconData {
        rgba: FLAME.to_vec(),
        width: 64,
        height: 64,
    }
}

pub fn flame(p: &Painter, center: Pos2, size: f32) {
    let id = egui::Id::unique("flare-mark");
    let ctx = p.ctx();
    let texture = ctx
        .data(|d| d.get_temp::<egui::TextureHandle>(id))
        .unwrap_or_else(|| {
            let image = egui::ColorImage::from_rgba_unmultiplied([64, 64], FLAME);
            let t = ctx.load_texture("Flare", image, egui::TextureOptions::LINEAR);
            ctx.data_mut(|d| d.insert_temp(id, t.clone()));
            t
        });
    p.image(
        texture.id(),
        egui::Rect::from_center_size(center, Vec2::splat(size)),
        egui::Rect::from_min_max(Pos2::ZERO, egui::pos2(1., 1.)),
        Color32::WHITE,
    );
}

// Flare dark studio palette
pub const BG_BASE: Color32 = Color32::from_rgb(14, 14, 16);
pub const BG_TOPBAR: Color32 = Color32::from_rgb(16, 16, 18);
pub const BG_CARD: Color32 = Color32::from_rgb(23, 23, 26);
pub const BG_ELEVATED: Color32 = Color32::from_rgb(34, 34, 38);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(52, 52, 57);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(246, 246, 248);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(172, 172, 180);
pub const ACCENT_FLARE: Color32 = Color32::from_rgb(255, 96, 27);
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(251, 191, 36);
pub const ACCENT_RED: Color32 = Color32::from_rgb(255, 68, 72);
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(65, 200, 102);

pub fn install_fonts(ctx: &egui::Context) {
    let mut defs = egui::FontDefinitions::default();
    let dir = std::path::PathBuf::from(
        std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()),
    )
    .join("Fonts");
    for (file, family) in [
        ("segoeui.ttf", FontFamily::Proportional),
        ("seguisb.ttf", FontFamily::Name("semibold".into())),
        ("segmdl2.ttf", FontFamily::Name("icons".into())),
    ] {
        let mut names = defs.families[&FontFamily::Proportional].clone();
        if let Ok(bytes) = std::fs::read(dir.join(file)) {
            defs.font_data
                .insert(file.into(), Arc::new(FontData::from_owned(bytes)));
            names.insert(0, file.into());
        }
        defs.families.insert(family, names);
    }
    ctx.set_fonts(defs);
}

pub fn font(size: f32) -> FontId {
    FontId::proportional(size)
}
pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}
pub fn icon(p: &Painter, center: Pos2, glyph: &str, size: f32, color: Color32) {
    p.text(
        center,
        Align2::CENTER_CENTER,
        glyph,
        FontId::new(size, FontFamily::Name("icons".into())),
        color,
    );
}

pub fn apply_flare_theme(ctx: &egui::Context) {
    install_fonts(ctx);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_BASE;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(11, 11, 13);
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

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(44, 44, 49);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(44, 44, 49);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_FLARE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = Color32::from_rgb(54, 54, 59);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(54, 54, 59);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_AMBER);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(255, 96, 27, 65);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_FLARE);

    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);

    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.spacing.item_spacing = Vec2::new(10.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.slider_width = 156.0;
    style.text_styles.insert(egui::TextStyle::Body, font(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, bold(14.0));
    ctx.set_style_of(egui::Theme::Dark, style);
}
