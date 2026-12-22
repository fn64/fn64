//! Obsidian palette and egui style shared by the home view and the drawer.

use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Vec2};

pub const CANVAS: Color32 = Color32::from_rgb(0x0D, 0x0F, 0x14);
pub const SURFACE: Color32 = Color32::from_rgb(0x15, 0x18, 0x21);
pub const HAIRLINE: Color32 = Color32::from_rgb(0x23, 0x26, 0x30);
pub const TEXT: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x8B, 0x91, 0xA1);
pub const AMBER: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
pub const EMERALD: Color32 = Color32::from_rgb(0x22, 0xC5, 0x5E);
pub(crate) const ALERT: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);
pub(crate) const RAISED: Color32 = Color32::from_rgb(0x1C, 0x20, 0x2C);

pub(crate) fn apply_couch_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = CANVAS;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = CANVAS;
    visuals.override_text_color = Some(TEXT);
    visuals.selection.bg_fill = AMBER.gamma_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0, AMBER);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, HAIRLINE);
    for (widget, fill, stroke) in [
        (&mut visuals.widgets.inactive, RAISED, HAIRLINE),
        (&mut visuals.widgets.hovered, RAISED, TEXT_MUTED),
        // egui styles keyboard/gamepad focus as `active`.
        (&mut visuals.widgets.active, RAISED, AMBER),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::new(1.0, stroke);
        widget.corner_radius = CornerRadius::same(8);
    }
    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        for (text_style, size, family) in [
            (TextStyle::Small, 12.0, FontFamily::Proportional),
            (TextStyle::Body, 14.0, FontFamily::Proportional),
            (TextStyle::Button, 14.0, FontFamily::Proportional),
            (TextStyle::Monospace, 12.5, FontFamily::Monospace),
            (TextStyle::Heading, 22.0, FontFamily::Proportional),
        ] {
            style
                .text_styles
                .insert(text_style, FontId::new(size, family));
        }
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(12.0, 6.0);
    });
}
