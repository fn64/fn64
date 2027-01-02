//! design tokens, bundled SIL OFL-1.1 typography, and
//! desktop/TV scale density shared by the Home view, Floating `F1` Quick Drawer,
//! Docked Couch Drawer, and 4P Online Room.

use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle, Vec2,
};

use super::cjk_fonts::{append_cjk_fallback, system_cjk_fallback_font};

// ── Color Tokens ──────────────────────────────────────────

pub const CANVAS: Color32 = Color32::from_rgb(0x06, 0x07, 0x0A);
/// Calm Cinema Gallery Home Shell surfaces (100% solid/alpha fills, zero blur).
pub(crate) const HOME_BG: Color32 = Color32::from_rgb(0x0C, 0x0E, 0x13);
pub(crate) const TOPBAR_BG: Color32 = Color32::from_rgb(0x0F, 0x12, 0x19);
pub(crate) const DOCK_BG: Color32 = Color32::from_rgb(0x14, 0x18, 0x21);
/// Const helper to build a premultiplied `Color32` from unmultiplied sRGBA channels.
const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    let pr = ((r as u16 * a as u16 + 127) / 255) as u8;
    let pg = ((g as u16 * a as u16 + 127) / 255) as u8;
    let pb = ((b as u16 * a as u16 + 127) / 255) as u8;
    Color32::from_rgba_premultiplied(pr, pg, pb, a)
}

pub(crate) const CTA_BG: Color32 = Color32::from_rgb(0xF4, 0xF6, 0xFA);
pub(crate) const CTA_BG_ACTIVE: Color32 = Color32::from_rgb(0xE2, 0xE6, 0xEE);
pub(crate) const CTA_FG: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x12);
pub(crate) const CTA_BADGE_BG: Color32 = rgba(11, 13, 18, 18);
pub(crate) const CTA_BADGE_BORDER: Color32 = rgba(11, 13, 18, 38);
pub(crate) const CTA_BADGE_TEXT: Color32 = Color32::from_rgb(0x30, 0x35, 0x42);
/// Backwards-compatible alias for the single unified titanium-ivory focus ring.
pub(crate) const HOME_FOCUS_RING: Color32 = FOCUS_RING;
/// Semantic recessed surface well (`#10131B`), interactive chip surface
/// (`#181D28`), and hover surface (`#1B202C`).
#[allow(dead_code)]
pub const SURFACE_SUBTLE: Color32 = Color32::from_rgb(0x10, 0x13, 0x1B);
#[allow(dead_code)]
pub const SURFACE_INTERACTIVE: Color32 = Color32::from_rgb(0x18, 0x1D, 0x28);
pub const SURFACE_HOVER: Color32 = Color32::from_rgb(0x1B, 0x20, 0x2C);
/// Overlaid right-edge Esc Command Rail tokens (Obsidian Cinema, solid/alpha only).
pub(crate) const RAIL_SCRIM: Color32 = CTA_FG;
pub(crate) const RAIL_BG: Color32 = Color32::from_rgba_premultiplied(10, 12, 17, 240);
pub(crate) const RAIL_CARD_BG: Color32 = Color32::from_rgb(0x13, 0x16, 0x1F);
pub(crate) const RAIL_CARD_HOVER: Color32 = SURFACE_HOVER;
pub(crate) const RAIL_BORDER: Color32 = Color32::from_rgba_premultiplied(24, 24, 24, 24);
pub const SURFACE: Color32 = Color32::from_rgb(0x0E, 0x10, 0x16);
pub const SURFACE_ELEVATED: Color32 = Color32::from_rgb(0x14, 0x17, 0x20);
pub const RAISED: Color32 = Color32::from_rgb(0x1A, 0x1E, 0x2A);
/// Honest no-blur `egui 0.36` glass fill (`rgba(10, 11, 15, 0.92)`).
pub const GLASS: Color32 = Color32::from_rgba_premultiplied(9, 10, 14, 235);
/// Quiet 1 px borders and dividers (`rgba(255, 255, 255, 0.08)`).
pub const HAIRLINE: Color32 = Color32::from_rgba_premultiplied(20, 20, 20, 20);
/// Elevated panel strokes and drawer frame (`rgba(255, 255, 255, 0.14)`).
pub const HAIRLINE_STRONG: Color32 = Color32::from_rgba_premultiplied(36, 36, 36, 36);
/// Pure titanium-ivory focus ring.
///
/// Visual rule across shelf, rail, and form controls:
/// **white ring = focus, fill = selected**.
pub const FOCUS_RING: Color32 = Color32::from_rgb(0xF4, 0xF5, 0xF7);
/// Selected-state fills paired with `FOCUS_RING` (fill = selected, white ring = focus).
#[allow(dead_code)]
pub(crate) const SELECTED_FILL: Color32 = CTA_BG;
#[allow(dead_code)]
pub(crate) const SELECTED_FG: Color32 = CTA_FG;
#[allow(dead_code)]
pub(crate) const SELECTED_ROW_FILL: Color32 = RAISED;
pub(crate) const HOVER_WASH: Color32 = rgba(255, 255, 255, 14);
pub(crate) const DROP_ZONE_HOVER_FILL: Color32 = rgba(244, 245, 247, 18);
pub const TEXT: Color32 = Color32::from_rgb(0xF5, 0xF6, 0xF8);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0xB4, 0xBA, 0xC7);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x84, 0x8B, 0x9B);
/// Semantic ready accent — strictly status dots and positive badges.
pub const READY: Color32 = Color32::from_rgb(0x34, 0xC7, 0x7B);
pub(crate) const READY_BG: Color32 = rgba(52, 199, 123, 24);
pub(crate) const READY_BORDER: Color32 = rgba(52, 199, 123, 82);
pub(crate) const READY_TEXT: Color32 = Color32::from_rgb(0x88, 0xE6, 0xB3);
pub(crate) const READY_ROW_BG: Color32 = rgba(17, 38, 31, 230);
pub(crate) const READY_ROW_HOVER: Color32 = rgba(24, 52, 42, 238);
pub(crate) const READY_ROW_BORDER: Color32 = rgba(52, 199, 123, 96);
/// Semantic building accent — strictly 7 px status dots and 3 px progress hairlines.
pub const BUILDING: Color32 = Color32::from_rgb(0xE5, 0xA9, 0x3C);
pub(crate) const BUILDING_BG: Color32 = rgba(229, 169, 60, 22);
pub(crate) const BUILDING_BORDER: Color32 = rgba(229, 169, 60, 82);
/// Semantic alert accent — errors, desync banners, and destructive actions.
pub const ALERT: Color32 = Color32::from_rgb(0xE5, 0x6B, 0x6F);
pub(crate) const ALERT_BG: Color32 = rgba(229, 107, 111, 22);
pub(crate) const ALERT_BORDER_STRONG: Color32 = rgba(229, 107, 111, 88);
pub(crate) const ALERT_HOVER_TINT: Color32 = rgba(229, 107, 111, 28);

/// Derive an unmultiplied translucent variant from a semantic `Color32` token.
pub(crate) fn color_with_alpha(color: Color32, alpha: u8) -> Color32 {
    let [r, g, b, _] = color.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

// ── Corner Radius Tokens ──────────────────────────────────

pub const RADIUS_XS: u8 = 5;
pub const RADIUS_SM: u8 = 6;
pub const RADIUS_MD: u8 = 8;
pub const RADIUS_LG: u8 = 12;
pub const RADIUS_PILL: u8 = 99;

/// Shared Obsidian Cinema form tokens (recessed inputs, destructive tints,
/// and unified control geometry shared across Settings, Modals, and Command Rail).
#[allow(dead_code)]
pub(crate) const INPUT_BG: Color32 = Color32::from_rgb(0x0A, 0x0C, 0x12);
#[allow(dead_code)]
pub(crate) const ALERT_BG_HOVER: Color32 = Color32::from_rgb(0x28, 0x18, 0x1D);
#[allow(dead_code)]
pub(crate) const ALERT_BORDER: Color32 = Color32::from_rgba_premultiplied(86, 40, 42, 96);
#[allow(dead_code)]
pub(crate) const FORM_RADIUS_PILL: u8 = 7;
#[allow(dead_code)]
pub(crate) const FORM_RADIUS_CONTROL: u8 = RADIUS_MD;
#[allow(dead_code)]
pub(crate) const FORM_RADIUS_TRACK: u8 = 9;
#[allow(dead_code)]
pub(crate) const FORM_BUTTON_HEIGHT: f32 = 36.0;
#[allow(dead_code)]
pub(crate) const FORM_INPUT_HEIGHT: f32 = 34.0;
#[allow(dead_code)]
pub(crate) const FORM_MENU_ROW_HEIGHT: f32 = 34.0;
#[allow(dead_code)]
pub(crate) const FORM_TOGGLE_MIN_HEIGHT: f32 = 38.0;

// ── Semantic Typography Scale (Strict 12 pt Floor / 14 pt Legend Floor) ─────

/// Hero and top-level view headings.
pub const TYPE_DISPLAY: f32 = 22.0;
/// Panel titles, subview headers, and compact rail headings.
pub const TYPE_TITLE: f32 = 18.0;
/// Primary body copy and primary CTA labels.
pub const TYPE_BODY: f32 = 14.0;
/// Interactive control labels, menu rows, and form triggers.
pub const TYPE_LABEL: f32 = 13.0;
/// Captions, badges, status pills, and section headers (strict 12 pt floor).
pub const TYPE_CAPTION: f32 = 12.0;
/// Footer and rail button legends (strict 14 pt couch/TV legibility floor).
pub const TYPE_LEGEND: f32 = 14.0;

const _: () = {
    assert!(TYPE_CAPTION >= 12.0);
    assert!(TYPE_LEGEND >= 14.0);
    assert!(TYPE_DISPLAY > TYPE_TITLE);
    assert!(TYPE_TITLE > TYPE_BODY);
    assert!(TYPE_BODY > TYPE_LABEL);
    assert!(TYPE_LABEL > TYPE_CAPTION);
};

// ── Unified Focus Ring Geometry ───────────────────────────

/// Consistent outer focus ring weight across shelf cards, rail rows, and form
/// controls in Compact/Couch density.
pub const FOCUS_RING_WIDTH_BASE: f32 = 1.5;
/// Elevated focus ring weight for 10-foot living-room TV legibility.
pub const FOCUS_RING_WIDTH_TV: f32 = 2.0;

/// Focus ring stroke width for `scale`, keeping shelf/panels unified and
/// scaling cleanly in TV mode.
pub const fn focus_ring_width(scale: UiScaleMode) -> f32 {
    match scale {
        UiScaleMode::Compact | UiScaleMode::Couch => FOCUS_RING_WIDTH_BASE,
        UiScaleMode::Tv => FOCUS_RING_WIDTH_TV,
    }
}

/// Unified focus ring stroke: **white ring = focus, fill = selected**.
pub const fn focus_ring_stroke(scale: UiScaleMode) -> Stroke {
    Stroke {
        width: focus_ring_width(scale),
        color: FOCUS_RING,
    }
}

const UI_SCALE_MODE_DATA_KEY: &str = "fn64-ui-scale-mode";

/// Store the active [`UiScaleMode`] on `ctx` so shared focus-ring painters
/// scale ring weight automatically in TV mode.
#[allow(dead_code)]
pub(crate) fn set_ctx_ui_scale_mode(ctx: &egui::Context, mode: UiScaleMode) {
    let id = egui::Id::new(UI_SCALE_MODE_DATA_KEY);
    ctx.data_mut(|d| d.insert_temp(id, mode));
}

/// Read the active [`UiScaleMode`] from `ctx`.
///
/// Prefers an explicit [`set_ctx_ui_scale_mode`] value when present, and
/// otherwise infers the density stop from `ctx.pixels_per_point()` (which
/// `CouchUi` sets to `os_scale_factor * scale_mode.factor()` on every frame) so
/// TV mode (`1.5x`, `1.875x`, `2.25x`, `3.0x`) scales focus rings to
/// [`FOCUS_RING_WIDTH_TV`] on the real production path while preserving
/// [`FOCUS_RING_WIDTH_BASE`] at `Compact`/`Couch` (including 2x Retina).
pub(crate) fn current_ui_scale_mode(ctx: &egui::Context) -> UiScaleMode {
    let id = egui::Id::new(UI_SCALE_MODE_DATA_KEY);
    if let Some(explicit) = ctx.data(|d| d.get_temp::<UiScaleMode>(id)) {
        return explicit;
    }
    let ppp = ctx.pixels_per_point();
    if (ppp - 1.5).abs() < 0.05
        || (ppp - 1.875).abs() < 0.05
        || (ppp - 2.25).abs() < 0.05
        || ppp >= 2.75
    {
        UiScaleMode::Tv
    } else if (ppp - 1.25).abs() < 0.05 || (ppp - 2.5).abs() < 0.05 {
        UiScaleMode::Couch
    } else {
        UiScaleMode::Compact
    }
}

/// Legacy token aliases preserved for callers outside `fn64-ui`.
pub const AMBER: Color32 = BUILDING;
pub const EMERALD: Color32 = READY;

// -- 3-Stop UI Density Scale (Compact 1x / Couch 1.25x / TV 1.5x) -------------

/// Explicit UI density mode:
/// - `Compact` (`1.0x`): dense desktop monitor viewing distance.
/// - `Couch` (`1.25x`, default): balanced desktop/laptop and living-room readability.
/// - `Tv` (`1.5x`): 10-foot living-room television legibility.
///
/// Legacy serialized values (`Desktop` -> `Compact`, `CouchTv` -> `Tv`) are
/// accepted via serde aliases for backwards-compatible config loading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UiScaleMode {
    #[serde(
        rename = "compact",
        alias = "Compact",
        alias = "desktop",
        alias = "Desktop",
        alias = "1x"
    )]
    Compact,
    #[default]
    #[serde(rename = "couch", alias = "Couch", alias = "1.25x")]
    Couch,
    #[serde(
        rename = "tv",
        alias = "Tv",
        alias = "TV",
        alias = "couch-tv",
        alias = "couch_tv",
        alias = "CouchTv",
        alias = "couchtv",
        alias = "1.5x"
    )]
    Tv,
}

impl UiScaleMode {
    pub const ALL: [Self; 3] = [Self::Compact, Self::Couch, Self::Tv];

    pub const fn factor(self) -> f32 {
        match self {
            Self::Compact => 1.0,
            Self::Couch => 1.25,
            Self::Tv => 1.5,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact (1x)",
            Self::Couch => "Couch (1.25x)",
            Self::Tv => "TV (1.5x)",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Compact => Self::Couch,
            Self::Couch => Self::Tv,
            Self::Tv => Self::Compact,
        }
    }

    pub const fn toggled(self) -> Self {
        self.next()
    }
}

// ── Bundled SIL OFL-1.1 Static Weights (Zero Reserved Font Names) ───────────

const FONT_DISPLAY_SB: &[u8] = include_bytes!("../../assets/fonts/InstrumentSans-SemiBold.ttf");
const FONT_UI_REG: &[u8] = include_bytes!("../../assets/fonts/Inter-Regular.ttf");
const FONT_UI_MED: &[u8] = include_bytes!("../../assets/fonts/Inter-Medium.ttf");
const FONT_UI_SB: &[u8] = include_bytes!("../../assets/fonts/Inter-SemiBold.ttf");
const FONT_MONO_MED: &[u8] = include_bytes!("../../assets/fonts/JetBrainsMono-Medium.ttf");
const FONT_MONO_SB: &[u8] = include_bytes!("../../assets/fonts/JetBrainsMono-SemiBold.ttf");

/// Named font family keys: egui treats each `FontFamily`'s `Vec<String>` as a
/// glyph-fallback chain rather than a weight axis, so each static weight gets
/// its own explicit `FontFamily::Name`.
pub const FAMILY_DISPLAY_SB: &str = "display-sb";
pub const FAMILY_UI_MED: &str = "ui-med";
pub const FAMILY_UI_SB: &str = "ui-sb";
pub const FAMILY_MONO_SB: &str = "mono-sb";

pub(crate) fn display_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FAMILY_DISPLAY_SB.into()))
}

pub(crate) fn ui_regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub(crate) fn ui_medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FAMILY_UI_MED.into()))
}

pub(crate) fn ui_semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FAMILY_UI_SB.into()))
}

pub(crate) fn mono_medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

pub(crate) fn mono_semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FAMILY_MONO_SB.into()))
}

#[allow(dead_code)]
pub(crate) fn font_display() -> FontId {
    display_font(TYPE_DISPLAY)
}

#[allow(dead_code)]
pub(crate) fn font_title() -> FontId {
    display_font(TYPE_TITLE)
}

#[allow(dead_code)]
pub(crate) fn font_body() -> FontId {
    ui_regular(TYPE_BODY)
}

#[allow(dead_code)]
pub(crate) fn font_body_semibold() -> FontId {
    ui_semibold(TYPE_BODY)
}

#[allow(dead_code)]
pub(crate) fn font_label() -> FontId {
    ui_medium(TYPE_LABEL)
}

#[allow(dead_code)]
pub(crate) fn font_label_semibold() -> FontId {
    ui_semibold(TYPE_LABEL)
}

#[allow(dead_code)]
pub(crate) fn font_caption() -> FontId {
    ui_regular(TYPE_CAPTION)
}

#[allow(dead_code)]
pub(crate) fn font_caption_medium() -> FontId {
    ui_medium(TYPE_CAPTION)
}

#[allow(dead_code)]
pub(crate) fn font_caption_semibold() -> FontId {
    ui_semibold(TYPE_CAPTION)
}

#[allow(dead_code)]
pub(crate) fn font_caption_mono() -> FontId {
    mono_medium(TYPE_CAPTION)
}

#[allow(dead_code)]
pub(crate) fn font_legend() -> FontId {
    ui_medium(TYPE_LEGEND)
}

#[allow(dead_code)]
pub(crate) fn font_legend_mono() -> FontId {
    mono_medium(TYPE_LEGEND)
}

/// Build `egui`'s default [`FontDefinitions`] with the verified OS
/// Japanese/CJK fallback appended last in every [`FontFamily`].
///
/// Preserves `egui`'s default Latin typeface (`Ubuntu-Light` / `Hack`)
/// byte-identically for callers such as generated cartridge icons while
/// enabling Japanese/CJK glyph fallback.
pub fn default_font_definitions_with_cjk_fallback() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    append_cjk_fallback(&mut fonts, system_cjk_fallback_font());
    fonts
}

/// Build the shared `fn64-ui` font definitions with bundled SIL OFL-1.1 Latin
/// weights first and the verified OS Japanese/CJK fallback appended last in
/// every [`FontFamily`].
pub fn build_font_definitions() -> FontDefinitions {
    build_font_definitions_with_fallback(system_cjk_fallback_font())
}

pub(crate) fn build_font_definitions_with_fallback(
    cjk_fallback: Option<Arc<FontData>>,
) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "instrument-sans-sb".to_owned(),
        Arc::new(FontData::from_static(FONT_DISPLAY_SB)),
    );
    fonts.font_data.insert(
        "inter-reg".to_owned(),
        Arc::new(FontData::from_static(FONT_UI_REG)),
    );
    fonts.font_data.insert(
        "inter-med".to_owned(),
        Arc::new(FontData::from_static(FONT_UI_MED)),
    );
    fonts.font_data.insert(
        "inter-sb".to_owned(),
        Arc::new(FontData::from_static(FONT_UI_SB)),
    );
    fonts.font_data.insert(
        "jetbrains-mono-med".to_owned(),
        Arc::new(FontData::from_static(FONT_MONO_MED)),
    );
    fonts.font_data.insert(
        "jetbrains-mono-sb".to_owned(),
        Arc::new(FontData::from_static(FONT_MONO_SB)),
    );

    let default_prop = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let default_mono = fonts
        .families
        .get(&FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();

    // Primary Proportional -> Inter Regular (with frozen tnum) + default fallback chain.
    let mut prop = vec!["inter-reg".to_owned()];
    prop.extend(default_prop.iter().cloned());
    fonts.families.insert(FontFamily::Proportional, prop);

    // Primary Monospace -> JetBrains Mono Medium + Inter Medium + default fallback.
    let mut mono = vec!["jetbrains-mono-med".to_owned(), "inter-med".to_owned()];
    mono.extend(default_mono.iter().cloned());
    fonts.families.insert(FontFamily::Monospace, mono);

    // Display SemiBold -> Instrument Sans SemiBold + Inter SemiBold + fallback.
    let mut display_sb = vec!["instrument-sans-sb".to_owned(), "inter-sb".to_owned()];
    display_sb.extend(default_prop.iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name(FAMILY_DISPLAY_SB.into()), display_sb);

    // UI Medium -> Inter Medium + Inter Regular + fallback.
    let mut ui_med = vec!["inter-med".to_owned(), "inter-reg".to_owned()];
    ui_med.extend(default_prop.iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name(FAMILY_UI_MED.into()), ui_med);

    // UI SemiBold -> Inter SemiBold + Inter Regular + fallback.
    let mut ui_sb = vec!["inter-sb".to_owned(), "inter-reg".to_owned()];
    ui_sb.extend(default_prop);
    fonts
        .families
        .insert(FontFamily::Name(FAMILY_UI_SB.into()), ui_sb);

    // Monospace SemiBold -> JetBrains Mono SemiBold + Medium + fallback.
    let mut mono_sb = vec![
        "jetbrains-mono-sb".to_owned(),
        "jetbrains-mono-med".to_owned(),
    ];
    mono_sb.extend(default_mono);
    fonts
        .families
        .insert(FontFamily::Name(FAMILY_MONO_SB.into()), mono_sb);

    append_cjk_fallback(&mut fonts, cjk_fallback);

    fonts
}

pub(crate) fn apply_couch_theme(ctx: &egui::Context) {
    ctx.set_fonts(build_font_definitions());

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = CANVAS;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = SURFACE;
    visuals.faint_bg_color = SURFACE_ELEVATED;
    visuals.override_text_color = Some(TEXT);
    visuals.window_stroke = Stroke::new(1.0, HAIRLINE_STRONG);
    visuals.window_corner_radius = CornerRadius::same(RADIUS_LG);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(244, 245, 247, 38);
    visuals.selection.stroke = Stroke::new(1.0, FOCUS_RING);
    visuals.widgets.noninteractive.bg_fill = SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, HAIRLINE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(RADIUS_MD);

    for (widget, fill, stroke, fg) in [
        (&mut visuals.widgets.inactive, RAISED, HAIRLINE, TEXT),
        (
            &mut visuals.widgets.hovered,
            Color32::from_rgb(0x22, 0x27, 0x36),
            HAIRLINE_STRONG,
            TEXT,
        ),
        // Keyboard/gamepad focus uses pure titanium-ivory FOCUS_RING.
        (&mut visuals.widgets.active, RAISED, FOCUS_RING, TEXT),
        (&mut visuals.widgets.open, RAISED, HAIRLINE_STRONG, TEXT),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::new(1.0, stroke);
        widget.fg_stroke = Stroke::new(1.0, fg);
        widget.corner_radius = CornerRadius::same(RADIUS_MD);
    }

    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        for (text_style, font_id) in [
            (TextStyle::Small, font_caption()),
            (TextStyle::Body, font_body()),
            (TextStyle::Button, font_label()),
            (TextStyle::Monospace, font_caption_mono()),
            (TextStyle::Heading, font_display()),
        ] {
            style.text_styles.insert(text_style, font_id);
        }
        style.spacing.scroll = egui::style::ScrollStyle::solid();
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(12.0, 6.5);
        style.interaction.selectable_labels = false;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solid_scrollbar_reserves_a_gutter_beside_cards() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let scroll = ctx.global_style().spacing.scroll;
        assert!(!scroll.floating);
        assert!(scroll.bar_inner_margin >= 4.0);
    }

    #[test]
    fn bundled_ofl_licenses_exist_and_declare_zero_reserved_font_names() {
        const LICENSES: [(&str, &str); 3] = [
            (
                "OFL-InstrumentSans.txt",
                include_str!("../../assets/fonts/LICENSES/OFL-InstrumentSans.txt"),
            ),
            (
                "OFL-Inter.txt",
                include_str!("../../assets/fonts/LICENSES/OFL-Inter.txt"),
            ),
            (
                "OFL-JetBrainsMono.txt",
                include_str!("../../assets/fonts/LICENSES/OFL-JetBrainsMono.txt"),
            ),
        ];
        for (name, text) in LICENSES {
            assert!(
                text.contains("SIL OPEN FONT LICENSE Version 1.1"),
                "{name} must contain verbatim SIL OFL 1.1 text"
            );
            let preamble: String = text.lines().take(12).collect::<Vec<_>>().join("\n");
            assert!(
                !preamble.contains("Reserved Font Name"),
                "{name} preamble unexpectedly declares a Reserved Font Name: {preamble}"
            );
        }
    }

    #[test]
    fn font_definitions_register_distinct_named_families_per_weight() {
        let defs = build_font_definitions();
        for key in [
            "instrument-sans-sb",
            "inter-reg",
            "inter-med",
            "inter-sb",
            "jetbrains-mono-med",
            "jetbrains-mono-sb",
        ] {
            assert!(defs.font_data.contains_key(key), "missing font data {key}");
        }
        assert_eq!(
            defs.families[&FontFamily::Name(FAMILY_DISPLAY_SB.into())][0],
            "instrument-sans-sb"
        );
        assert_eq!(defs.families[&FontFamily::Proportional][0], "inter-reg");
        assert_eq!(
            defs.families[&FontFamily::Name(FAMILY_UI_MED.into())][0],
            "inter-med"
        );
        assert_eq!(
            defs.families[&FontFamily::Name(FAMILY_UI_SB.into())][0],
            "inter-sb"
        );
        assert_eq!(
            defs.families[&FontFamily::Monospace][0],
            "jetbrains-mono-med"
        );
        assert_eq!(
            defs.families[&FontFamily::Name(FAMILY_MONO_SB.into())][0],
            "jetbrains-mono-sb"
        );
    }

    #[test]
    fn scale_modes_provide_three_stops_and_couch_default() {
        assert_eq!(UiScaleMode::default(), UiScaleMode::Couch);
        assert!((UiScaleMode::Compact.factor() - 1.0).abs() < f32::EPSILON);
        assert!((UiScaleMode::Couch.factor() - 1.25).abs() < f32::EPSILON);
        assert!((UiScaleMode::Tv.factor() - 1.5).abs() < f32::EPSILON);
        assert_eq!(UiScaleMode::Compact.label(), "Compact (1x)");
        assert_eq!(UiScaleMode::Couch.label(), "Couch (1.25x)");
        assert_eq!(UiScaleMode::Tv.label(), "TV (1.5x)");
        assert_eq!(UiScaleMode::Compact.toggled(), UiScaleMode::Couch);
        assert_eq!(UiScaleMode::Couch.toggled(), UiScaleMode::Tv);
        assert_eq!(UiScaleMode::Tv.toggled(), UiScaleMode::Compact);
    }

    #[test]
    fn semantic_typography_and_surface_tokens_enforce_floors_and_unification() {
        const {
            assert!(TYPE_CAPTION >= 12.0);
            assert!(TYPE_LEGEND >= 14.0);
        }
        assert_eq!(font_display().size, TYPE_DISPLAY);
        assert_eq!(font_title().size, TYPE_TITLE);
        assert_eq!(font_body().size, TYPE_BODY);
        assert_eq!(font_label().size, TYPE_LABEL);
        assert_eq!(font_caption().size, TYPE_CAPTION);
        assert_eq!(font_legend().size, TYPE_LEGEND);

        // Unified focus ring and surface tokens.
        assert_eq!(HOME_FOCUS_RING, FOCUS_RING);
        assert_eq!(RAIL_CARD_HOVER, SURFACE_HOVER);
        assert_eq!(SURFACE_SUBTLE, Color32::from_rgb(0x10, 0x13, 0x1B));
        assert_eq!(SURFACE_INTERACTIVE, Color32::from_rgb(0x18, 0x1D, 0x28));
        assert_eq!(SURFACE_HOVER, Color32::from_rgb(0x1B, 0x20, 0x2C));

        // Focus ring weight scales cleanly in TV mode while staying consistent at Compact/Couch.
        assert!((focus_ring_width(UiScaleMode::Compact) - 1.5).abs() < f32::EPSILON);
        assert!((focus_ring_width(UiScaleMode::Couch) - 1.5).abs() < f32::EPSILON);
        assert!((focus_ring_width(UiScaleMode::Tv) - 2.0).abs() < f32::EPSILON);
        assert_eq!(focus_ring_stroke(UiScaleMode::Couch), Stroke::new(1.5, FOCUS_RING));
        assert_eq!(focus_ring_stroke(UiScaleMode::Tv), Stroke::new(2.0, FOCUS_RING));

        // Context scale helper propagates TV ring width both via explicit setter
        // and via pixels_per_point inference on the production CouchUi path.
        let ctx = egui::Context::default();
        assert_eq!(current_ui_scale_mode(&ctx), UiScaleMode::Compact);
        set_ctx_ui_scale_mode(&ctx, UiScaleMode::Tv);
        assert_eq!(current_ui_scale_mode(&ctx), UiScaleMode::Tv);
    }
}
