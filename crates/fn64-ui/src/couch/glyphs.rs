//! Single-device-pure dynamic input glyphs painted strictly with
//! `egui::Painter` primitives (zero Unicode icon dependency).
//!
//! Every screen passes ONE active [`InputGlyphSet`] so keyboard keycaps and
//! gamepad button badges are never mixed on the same frame.

use egui::{
    Align2, Color32, CornerRadius, Painter, Pos2, Rect, Response, RichText, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2,
};

pub use super::model::{ControllerFamily, InputGlyphSet};
use super::theme::{
    font_caption_mono, font_legend, ALERT, BUILDING, FOCUS_RING, HAIRLINE, HAIRLINE_STRONG,
    RADIUS_XS, RAISED, READY, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};

/// Semantic UI action rendered through the active [`InputGlyphSet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiAction {
    Navigate,
    Select,
    Back,
    QuickMenu,
    Skip,
    Save,
    Load,
    Screenshot,
    RoomChat,
    PrevTab,
    NextTab,
}

impl InputGlyphSet {
    /// Pure ASCII cap label for `action` under this single input family.
    ///
    /// Guarantees single-device purity: `KeyboardMouse` emits keyboard caps
    /// only, while gamepad families emit device-native button labels only.
    pub const fn cap_label(self, action: UiAction) -> &'static str {
        match (self, action) {
            (Self::KeyboardMouse, UiAction::Navigate) => "Arrows",
            (Self::KeyboardMouse, UiAction::Select) => "Enter",
            (Self::KeyboardMouse, UiAction::Back) => "Esc",
            (Self::KeyboardMouse, UiAction::QuickMenu) => "F1",
            (Self::KeyboardMouse, UiAction::Skip) => "Esc",
            (Self::KeyboardMouse, UiAction::Save) => "F5",
            (Self::KeyboardMouse, UiAction::Load) => "F9",
            (Self::KeyboardMouse, UiAction::Screenshot) => "F12",
            (Self::KeyboardMouse, UiAction::RoomChat) => "Tab",
            (Self::KeyboardMouse, UiAction::PrevTab) => "PgUp",
            (Self::KeyboardMouse, UiAction::NextTab) => "PgDn",

            (Self::StandardAbxy, UiAction::Navigate) => "D-Pad",
            (Self::StandardAbxy, UiAction::Select) => "A",
            (Self::StandardAbxy, UiAction::Back) => "B",
            // Menu/Start goes to the game's Start button; the in-game menu opens
            // via the Home/Guide button or holding Start+Select.
            (Self::StandardAbxy, UiAction::QuickMenu) => "Home / Hold Start+Select",
            (Self::StandardAbxy, UiAction::Skip) => "Menu",
            (Self::StandardAbxy, UiAction::Save) => "RB",
            (Self::StandardAbxy, UiAction::Load) => "LB",
            (Self::StandardAbxy, UiAction::Screenshot) => "View",
            (Self::StandardAbxy, UiAction::RoomChat) => "View",
            (Self::StandardAbxy, UiAction::PrevTab) => "LB",
            (Self::StandardAbxy, UiAction::NextTab) => "RB",

            (Self::ShapeButtons, UiAction::Navigate) => "D-Pad",
            (Self::ShapeButtons, UiAction::Select) => "Cross",
            (Self::ShapeButtons, UiAction::Back) => "Circle",
            // Options goes to the game's Start button; the in-game menu opens
            // via the Home button or holding Start+Select.
            (Self::ShapeButtons, UiAction::QuickMenu) => "Home / Hold Start+Select",
            (Self::ShapeButtons, UiAction::Skip) => "Options",
            (Self::ShapeButtons, UiAction::Save) => "R1",
            (Self::ShapeButtons, UiAction::Load) => "L1",
            (Self::ShapeButtons, UiAction::Screenshot) => "Share",
            (Self::ShapeButtons, UiAction::RoomChat) => "Touchpad",
            (Self::ShapeButtons, UiAction::PrevTab) => "L1",
            (Self::ShapeButtons, UiAction::NextTab) => "R1",

            (Self::ClassicSixButton, UiAction::Navigate) => "D-Pad",
            (Self::ClassicSixButton, UiAction::Select) => "A",
            (Self::ClassicSixButton, UiAction::Back) => "B",
            // N64 pads open the in-game menu via Home or holding L+Start.
            (Self::ClassicSixButton, UiAction::QuickMenu) => "Home / Hold L+Start",
            (Self::ClassicSixButton, UiAction::Skip) => "Start",
            (Self::ClassicSixButton, UiAction::Save) => "R",
            (Self::ClassicSixButton, UiAction::Load) => "L",
            (Self::ClassicSixButton, UiAction::Screenshot) => "Capture",
            (Self::ClassicSixButton, UiAction::RoomChat) => "Z",
            (Self::ClassicSixButton, UiAction::PrevTab) => "L",
            (Self::ClassicSixButton, UiAction::NextTab) => "R",
        }
    }

    /// Accurate single-device-pure gesture phrase for opening or closing the
    /// in-game menu (matching `fn64-shell`'s Home button and hold-chord rules).
    pub const fn menu_open_gesture(self) -> &'static str {
        match self {
            Self::KeyboardMouse => "Esc / F1",
            Self::StandardAbxy | Self::ShapeButtons => "Home or Hold Start+Select",
            Self::ClassicSixButton => "Home or Hold L+Start",
        }
    }

    /// Resolve all pure cap labels for `hints` under this single glyph set.
    pub fn resolve_hint_labels(self, hints: &[UiActionHint<'_>]) -> Vec<&'static str> {
        hints
            .iter()
            .map(|hint| self.cap_label(hint.action))
            .collect()
    }
}

/// One action + short description pair rendered in a footer hint bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiActionHint<'a> {
    pub action: UiAction,
    pub label: &'a str,
}

impl<'a> UiActionHint<'a> {
    pub const fn new(action: UiAction, label: &'a str) -> Self {
        Self { action, label }
    }
}

/// Standard single-device-pure footer hint sets for Couch screens and drawers.
pub const HOME_FOOTER_HINTS: [UiActionHint<'static>; 4] = [
    UiActionHint::new(UiAction::Navigate, "Navigate"),
    UiActionHint::new(UiAction::Select, "Select"),
    UiActionHint::new(UiAction::NextTab, "Switch Tab"),
    UiActionHint::new(UiAction::Back, "Back"),
];

pub const FTUE_FOOTER_HINTS: [UiActionHint<'static>; 3] = [
    UiActionHint::new(UiAction::Navigate, "Navigate"),
    UiActionHint::new(UiAction::Select, "Continue"),
    UiActionHint::new(UiAction::Skip, "Skip to Library"),
];

pub const JOIN_MODAL_FOOTER_HINTS: [UiActionHint<'static>; 3] = [
    UiActionHint::new(UiAction::Navigate, "Navigate"),
    UiActionHint::new(UiAction::Select, "Confirm"),
    UiActionHint::new(UiAction::Back, "Close"),
];

pub const QUICK_DRAWER_FOOTER_HINTS: [UiActionHint<'static>; 4] = [
    UiActionHint::new(UiAction::Navigate, "Navigate"),
    UiActionHint::new(UiAction::Select, "Select"),
    UiActionHint::new(UiAction::NextTab, "Panel"),
    UiActionHint::new(UiAction::Back, "Resume"),
];

pub const QUICK_SUBVIEW_FOOTER_HINTS: [UiActionHint<'static>; 3] = [
    UiActionHint::new(UiAction::Navigate, "Navigate"),
    UiActionHint::new(UiAction::Select, "Toggle"),
    UiActionHint::new(UiAction::Back, "Back"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VectorGlyph {
    Keycap,
    DpadCross,
    CircleText { accent: Color32 },
    ShapeCross,
    ShapeCircle,
    MenuBars,
    ViewWindows,
    CaptureSquare,
    TouchpadRect,
    BumperPill,
    TriggerPill { accent: Color32 },
    CapsulePill,
}

fn glyph_style(glyph_set: InputGlyphSet, action: UiAction) -> VectorGlyph {
    match (glyph_set, action) {
        (InputGlyphSet::KeyboardMouse, _) => VectorGlyph::Keycap,

        (InputGlyphSet::StandardAbxy, UiAction::Navigate)
        | (InputGlyphSet::ShapeButtons, UiAction::Navigate)
        | (InputGlyphSet::ClassicSixButton, UiAction::Navigate) => VectorGlyph::DpadCross,

        (InputGlyphSet::StandardAbxy, UiAction::Select) => VectorGlyph::CircleText {
            accent: READY.gamma_multiply(0.75),
        },
        (InputGlyphSet::StandardAbxy, UiAction::Back) => VectorGlyph::CircleText {
            accent: ALERT.gamma_multiply(0.8),
        },
        (InputGlyphSet::StandardAbxy, UiAction::QuickMenu) => VectorGlyph::CapsulePill,
        (InputGlyphSet::StandardAbxy, UiAction::Skip) => VectorGlyph::MenuBars,
        (InputGlyphSet::StandardAbxy, UiAction::Screenshot | UiAction::RoomChat) => {
            VectorGlyph::ViewWindows
        }
        (
            InputGlyphSet::StandardAbxy,
            UiAction::Save | UiAction::Load | UiAction::PrevTab | UiAction::NextTab,
        ) => VectorGlyph::BumperPill,

        (InputGlyphSet::ShapeButtons, UiAction::Select) => VectorGlyph::ShapeCross,
        (InputGlyphSet::ShapeButtons, UiAction::Back) => VectorGlyph::ShapeCircle,
        (InputGlyphSet::ShapeButtons, UiAction::RoomChat) => VectorGlyph::TouchpadRect,
        (
            InputGlyphSet::ShapeButtons,
            UiAction::Save | UiAction::Load | UiAction::PrevTab | UiAction::NextTab,
        ) => VectorGlyph::BumperPill,
        (InputGlyphSet::ShapeButtons, UiAction::QuickMenu | UiAction::Skip | UiAction::Screenshot) => {
            VectorGlyph::CapsulePill
        }

        (InputGlyphSet::ClassicSixButton, UiAction::Select) => VectorGlyph::CircleText {
            accent: FOCUS_RING.gamma_multiply(0.65),
        },
        (InputGlyphSet::ClassicSixButton, UiAction::Back) => VectorGlyph::CircleText {
            accent: READY.gamma_multiply(0.75),
        },
        (InputGlyphSet::ClassicSixButton, UiAction::Skip) => VectorGlyph::TriggerPill {
            accent: ALERT.gamma_multiply(0.75),
        },
        (InputGlyphSet::ClassicSixButton, UiAction::QuickMenu) => VectorGlyph::TriggerPill {
            accent: BUILDING.gamma_multiply(0.8),
        },
        (InputGlyphSet::ClassicSixButton, UiAction::Screenshot) => VectorGlyph::CaptureSquare,
        (
            InputGlyphSet::ClassicSixButton,
            UiAction::Save | UiAction::Load | UiAction::PrevTab | UiAction::NextTab,
        ) => VectorGlyph::BumperPill,
        (InputGlyphSet::ClassicSixButton, UiAction::RoomChat) => VectorGlyph::TriggerPill {
            accent: HAIRLINE_STRONG,
        },
    }
}

/// Paint one vector glyph cap for `(glyph_set, action)` using pure
/// `egui::Painter` geometry (beveled keycaps for `KeyboardMouse`, geometric
/// vector badges and shoulder/trigger pills for gamepad families).
pub fn paint_glyph_cap(ui: &mut Ui, glyph_set: InputGlyphSet, action: UiAction) -> Response {
    let style = glyph_style(glyph_set, action);
    let label = glyph_set.cap_label(action);

    match style {
        VectorGlyph::Keycap => paint_keycap(ui, label),
        VectorGlyph::DpadCross => paint_vector_circle(ui, 21.0, HAIRLINE_STRONG, paint_dpad_cross),
        VectorGlyph::CircleText { accent } => paint_circle_text(ui, label, accent),
        VectorGlyph::ShapeCross => {
            paint_vector_circle(ui, 21.0, FOCUS_RING.gamma_multiply(0.55), paint_shape_cross)
        }
        VectorGlyph::ShapeCircle => {
            paint_vector_circle(ui, 21.0, ALERT.gamma_multiply(0.75), paint_shape_circle)
        }
        VectorGlyph::MenuBars => paint_vector_circle(ui, 21.0, HAIRLINE_STRONG, paint_menu_bars),
        VectorGlyph::ViewWindows => {
            paint_vector_circle(ui, 21.0, HAIRLINE_STRONG, paint_view_windows)
        }
        VectorGlyph::CaptureSquare => paint_capture_square(ui),
        VectorGlyph::TouchpadRect => paint_touchpad_pill(ui),
        VectorGlyph::BumperPill => paint_pill(ui, label, 10, HAIRLINE_STRONG, true),
        VectorGlyph::TriggerPill { accent } => paint_pill(ui, label, 8, accent, false),
        VectorGlyph::CapsulePill => paint_pill(ui, label, 10, HAIRLINE_STRONG, false),
    }
}

fn paint_keycap(ui: &mut Ui, label: &str) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font_caption_mono(), TEXT_SECONDARY);
    let size = Vec2::new((galley.size().x + 12.0).max(22.0), 20.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(RADIUS_XS),
        RAISED,
        Stroke::new(1.0, HAIRLINE_STRONG),
        StrokeKind::Inside,
    );
    // Subtle 1 px bottom bevel ledge distinguishes keyboard caps from gamepad pills.
    let ledge_y = rect.bottom() - 1.5;
    painter.line_segment(
        [
            Pos2::new(rect.left() + 4.0, ledge_y),
            Pos2::new(rect.right() - 4.0, ledge_y),
        ],
        Stroke::new(1.0, HAIRLINE),
    );
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    painter.galley(pos.min, galley, TEXT_SECONDARY);
    response
}

fn paint_circle_text(ui: &mut Ui, label: &str, accent: Color32) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font_caption_mono(), TEXT);
    let diameter = (galley.size().x + 11.0).max(21.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::hover());
    let painter = ui.painter();
    let radius = diameter * 0.5;
    painter.circle(
        rect.center(),
        radius - 0.5,
        RAISED,
        Stroke::new(1.25, accent),
    );
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    painter.galley(pos.min, galley, TEXT);
    response
}

fn paint_vector_circle(
    ui: &mut Ui,
    diameter: f32,
    border: Color32,
    draw_symbol: fn(&Painter, Rect),
) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::hover());
    let painter = ui.painter();
    painter.circle(
        rect.center(),
        diameter * 0.5 - 0.5,
        RAISED,
        Stroke::new(1.2, border),
    );
    draw_symbol(painter, rect);
    response
}

fn paint_dpad_cross(painter: &Painter, rect: Rect) {
    let c = rect.center();
    let arm = rect.width() * 0.28;
    let thick = (rect.width() * 0.14).max(2.6);
    let h_bar = Rect::from_center_size(c, Vec2::new(arm * 2.0, thick));
    let v_bar = Rect::from_center_size(c, Vec2::new(thick, arm * 2.0));
    painter.rect_filled(h_bar, CornerRadius::same(1), TEXT_SECONDARY);
    painter.rect_filled(v_bar, CornerRadius::same(1), TEXT_SECONDARY);
}

fn paint_shape_cross(painter: &Painter, rect: Rect) {
    let c = rect.center();
    let r = rect.width() * 0.21;
    let stroke = Stroke::new(1.6, TEXT);
    painter.line_segment([Pos2::new(c.x - r, c.y - r), Pos2::new(c.x + r, c.y + r)], stroke);
    painter.line_segment([Pos2::new(c.x + r, c.y - r), Pos2::new(c.x - r, c.y + r)], stroke);
}

fn paint_shape_circle(painter: &Painter, rect: Rect) {
    let r = rect.width() * 0.23;
    painter.circle_stroke(rect.center(), r, Stroke::new(1.6, ALERT));
}

fn paint_menu_bars(painter: &Painter, rect: Rect) {
    let c = rect.center();
    let half_w = rect.width() * 0.22;
    let gap = rect.height() * 0.16;
    let stroke = Stroke::new(1.4, TEXT_SECONDARY);
    for dy in [-gap, 0.0, gap] {
        painter.line_segment(
            [Pos2::new(c.x - half_w, c.y + dy), Pos2::new(c.x + half_w, c.y + dy)],
            stroke,
        );
    }
}

fn paint_view_windows(painter: &Painter, rect: Rect) {
    let c = rect.center();
    let stroke = Stroke::new(1.2, TEXT_SECONDARY);
    let back = Rect::from_center_size(Pos2::new(c.x - 1.5, c.y - 1.5), Vec2::new(6.5, 5.0));
    let front = Rect::from_center_size(Pos2::new(c.x + 1.8, c.y + 1.8), Vec2::new(6.5, 5.0));
    painter.rect_stroke(back, CornerRadius::same(1), stroke, StrokeKind::Middle);
    painter.rect(front, CornerRadius::same(1), RAISED, stroke, StrokeKind::Middle);
}

fn paint_capture_square(ui: &mut Ui) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        RAISED,
        Stroke::new(1.1, HAIRLINE_STRONG),
        StrokeKind::Inside,
    );
    painter.circle_stroke(rect.center(), 4.2, Stroke::new(1.3, TEXT_SECONDARY));
    response
}

fn paint_touchpad_pill(ui: &mut Ui) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(30.0, 20.0), Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(5),
        RAISED,
        Stroke::new(1.1, HAIRLINE_STRONG),
        StrokeKind::Inside,
    );
    let inner = rect.shrink2(Vec2::new(4.5, 4.5));
    painter.rect_stroke(
        inner,
        CornerRadius::same(2),
        Stroke::new(1.0, TEXT_MUTED),
        StrokeKind::Inside,
    );
    response
}

fn paint_pill(
    ui: &mut Ui,
    label: &str,
    radius: u8,
    border: Color32,
    bumper_contour: bool,
) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font_caption_mono(), TEXT_SECONDARY);
    let size = Vec2::new((galley.size().x + 16.0).max(26.0), 20.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    let corner = if bumper_contour {
        CornerRadius {
            nw: radius,
            ne: radius,
            sw: 5,
            se: 5,
        }
    } else {
        CornerRadius::same(radius)
    };
    painter.rect(
        rect,
        corner,
        RAISED,
        Stroke::new(1.1, border),
        StrokeKind::Inside,
    );
    if bumper_contour {
        // Subtle top bumper highlight arc.
        painter.add(Shape::line(
            vec![
                Pos2::new(rect.left() + 6.0, rect.top() + 1.5),
                Pos2::new(rect.right() - 6.0, rect.top() + 1.5),
            ],
            Stroke::new(1.0, HAIRLINE_STRONG),
        ));
    }
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    painter.galley(pos.min, galley, TEXT_SECONDARY);
    response
}

/// Paint a single glyph + label hint pair under `glyph_set`.
pub fn paint_action_hint(ui: &mut Ui, glyph_set: InputGlyphSet, hint: UiActionHint<'_>) {
    paint_glyph_cap(ui, glyph_set, hint.action);
    ui.label(
        RichText::new(hint.label)
            .font(font_legend())
            .color(TEXT_MUTED),
    );
}

/// Paint a single-device-pure footer hint bar for `hints` using `glyph_set`.
pub fn draw_footer_hint_bar(ui: &mut Ui, glyph_set: InputGlyphSet, hints: &[UiActionHint<'_>]) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (idx, hint) in hints.iter().enumerate() {
            if idx > 0 {
                ui.add_space(6.0);
            }
            paint_action_hint(ui, glyph_set, *hint);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_SETS: [InputGlyphSet; 4] = [
        InputGlyphSet::KeyboardMouse,
        InputGlyphSet::StandardAbxy,
        InputGlyphSet::ShapeButtons,
        InputGlyphSet::ClassicSixButton,
    ];

    const ALL_ACTIONS: [UiAction; 11] = [
        UiAction::Navigate,
        UiAction::Select,
        UiAction::Back,
        UiAction::QuickMenu,
        UiAction::Skip,
        UiAction::Save,
        UiAction::Load,
        UiAction::Screenshot,
        UiAction::RoomChat,
        UiAction::PrevTab,
        UiAction::NextTab,
    ];

    #[test]
    fn quick_menu_and_skip_glyphs_match_spec_per_device_family() {
        assert_eq!(
            InputGlyphSet::KeyboardMouse.cap_label(UiAction::QuickMenu),
            "F1"
        );
        assert_eq!(
            InputGlyphSet::StandardAbxy.cap_label(UiAction::QuickMenu),
            "Home / Hold Start+Select"
        );
        assert_eq!(
            InputGlyphSet::ShapeButtons.cap_label(UiAction::QuickMenu),
            "Home / Hold Start+Select"
        );
        assert_eq!(
            InputGlyphSet::ClassicSixButton.cap_label(UiAction::QuickMenu),
            "Home / Hold L+Start"
        );

        assert_eq!(InputGlyphSet::KeyboardMouse.menu_open_gesture(), "Esc / F1");
        assert_eq!(
            InputGlyphSet::StandardAbxy.menu_open_gesture(),
            "Home or Hold Start+Select"
        );
        assert_eq!(
            InputGlyphSet::ShapeButtons.menu_open_gesture(),
            "Home or Hold Start+Select"
        );
        assert_eq!(
            InputGlyphSet::ClassicSixButton.menu_open_gesture(),
            "Home or Hold L+Start"
        );

        assert_eq!(InputGlyphSet::KeyboardMouse.cap_label(UiAction::Skip), "Esc");
        assert_eq!(InputGlyphSet::StandardAbxy.cap_label(UiAction::Skip), "Menu");
        assert_eq!(InputGlyphSet::ShapeButtons.cap_label(UiAction::Skip), "Options");
        assert_eq!(InputGlyphSet::ClassicSixButton.cap_label(UiAction::Skip), "Start");
    }

    #[test]
    fn glyph_sets_stay_single_device_pure_and_ascii_only() {
        let kb_only = [
            "F1", "F5", "F9", "F12", "Esc", "Enter", "Tab", "Arrows", "PgUp", "PgDn",
        ];
        let pad_only = [
            "D-Pad",
            "Home / Hold Start+Select",
            "Home / Hold L+Start",
            "Options",
            "Cross",
            "Circle",
            "RB",
            "LB",
            "R1",
            "L1",
            "Menu",
            "View",
            "Touchpad",
            "Capture",
        ];

        for set in ALL_SETS {
            for action in ALL_ACTIONS {
                let cap = set.cap_label(action);
                assert!(!cap.is_empty());
                assert!(
                    cap.is_ascii(),
                    "{set:?} {action:?} emitted non-ASCII cap {cap:?}"
                );
                if set.is_gamepad() {
                    assert!(
                        !kb_only.contains(&cap),
                        "gamepad glyph set {set:?} leaked keyboard cap {cap:?}"
                    );
                } else {
                    assert!(
                        !pad_only.contains(&cap),
                        "keyboard glyph set leaked gamepad cap {cap:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn controller_family_maps_cleanly_to_input_glyph_set() {
        assert_eq!(
            ControllerFamily::ClassicSixButton.glyph_set(),
            InputGlyphSet::ClassicSixButton
        );
        assert_eq!(
            ControllerFamily::ShapeButtons.glyph_set(),
            InputGlyphSet::ShapeButtons
        );
        assert_eq!(
            ControllerFamily::StandardAbxy.glyph_set(),
            InputGlyphSet::StandardAbxy
        );
        assert_eq!(
            ControllerFamily::InvertedAbxy.glyph_set(),
            InputGlyphSet::StandardAbxy
        );
        assert_eq!(
            ControllerFamily::Generic.glyph_set(),
            InputGlyphSet::StandardAbxy
        );
        assert_eq!(
            ControllerFamily::Unknown.glyph_set(),
            InputGlyphSet::KeyboardMouse
        );
    }

    #[test]
    fn footer_hint_bars_render_vector_shapes_without_mixing_devices() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let bars: [&[UiActionHint<'static>]; 5] = [
            &HOME_FOOTER_HINTS,
            &FTUE_FOOTER_HINTS,
            &JOIN_MODAL_FOOTER_HINTS,
            &QUICK_DRAWER_FOOTER_HINTS,
            &QUICK_SUBVIEW_FOOTER_HINTS,
        ];
        for set in ALL_SETS {
            for bar in bars {
                let resolved = set.resolve_hint_labels(bar);
                assert_eq!(resolved.len(), bar.len());
                // Every resolved cap label in one bar belongs strictly to `set`.
                for (hint, label) in bar.iter().zip(resolved.iter()) {
                    assert_eq!(*label, set.cap_label(hint.action));
                }
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        draw_footer_hint_bar(ui, set, bar);
                    });
                });
                output.textures_delta.clear();
                assert!(
                    !output.shapes.is_empty(),
                    "expected painted vector shapes for {set:?}"
                );
            }
        }
    }

    #[test]
    fn every_action_paints_cleanly_across_all_four_glyph_sets() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        for set in ALL_SETS {
            for action in ALL_ACTIONS {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let resp = paint_glyph_cap(ui, set, action);
                        assert!(resp.rect.width() >= 20.0);
                        assert!(resp.rect.height() >= 20.0);
                    });
                });
                output.textures_delta.clear();
                assert!(
                    !output.shapes.is_empty(),
                    "expected painted shapes for {set:?} / {action:?}"
                );
            }
        }
    }
}
