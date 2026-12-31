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
pub(crate) const CTA_BG: Color32 = Color32::from_rgb(0xF4, 0xF6, 0xFA);
pub(crate) const CTA_FG: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x12);
pub(crate) const HOME_FOCUS_RING: Color32 = Color32::from_rgb(0xED, 0xF4, 0xFF);
/// Overlaid right-edge Esc Command Rail tokens (Obsidian Cinema, solid/alpha only).
pub(crate) const RAIL_BG: Color32 = Color32::from_rgba_premultiplied(10, 12, 17, 240);
pub(crate) const RAIL_CARD_BG: Color32 = Color32::from_rgb(0x13, 0x16, 0x1F);
pub(crate) const RAIL_CARD_HOVER: Color32 = Color32::from_rgb(0x1B, 0x20, 0x2C);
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
/// Pure titanium-ivory focus ring, primary action fill, and active tab underline.
pub const FOCUS_RING: Color32 = Color32::from_rgb(0xF4, 0xF5, 0xF7);
pub const TEXT: Color32 = Color32::from_rgb(0xF5, 0xF6, 0xF8);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0xB4, 0xBA, 0xC7);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x84, 0x8B, 0x9B);
/// Semantic ready accent — strictly status dots and positive badges.
pub const READY: Color32 = Color32::from_rgb(0x34, 0xC7, 0x7B);
/// Semantic building accent — strictly 7 px status dots and 3 px progress hairlines.
pub const BUILDING: Color32 = Color32::from_rgb(0xE5, 0xA9, 0x3C);
/// Semantic alert accent — errors, desync banners, and destructive actions.
pub const ALERT: Color32 = Color32::from_rgb(0xE5, 0x6B, 0x6F);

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
pub(crate) const FORM_RADIUS_CONTROL: u8 = 8;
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
    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(244, 245, 247, 38);
    visuals.selection.stroke = Stroke::new(1.0, FOCUS_RING);
    visuals.widgets.noninteractive.bg_fill = SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, HAIRLINE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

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
        widget.corner_radius = CornerRadius::same(8);
    }

    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        for (text_style, font_id) in [
            (TextStyle::Small, ui_regular(12.0)),
            (TextStyle::Body, ui_regular(14.0)),
            (TextStyle::Button, ui_medium(13.5)),
            (TextStyle::Monospace, mono_medium(12.5)),
            (TextStyle::Heading, display_font(22.0)),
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
}
