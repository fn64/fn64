//! Single-device-pure dynamic input glyphs painted strictly with
//! `egui::Painter` primitives (zero Unicode icon dependency).
//!
//! Every screen passes ONE active [`InputGlyphSet`] so keyboard keycaps and
//! gamepad button badges are never mixed on the same frame.

use egui::{Align2, CornerRadius, Response, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

pub use super::model::{ControllerFamily, InputGlyphSet};
use super::theme::{
    mono_medium, ui_regular, HAIRLINE_STRONG, RAISED, TEXT_MUTED, TEXT_SECONDARY,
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

            (Self::StandardAbxy, UiAction::Navigate) => "D-Pad",
            (Self::StandardAbxy, UiAction::Select) => "A",
            (Self::StandardAbxy, UiAction::Back) => "B",
            (Self::StandardAbxy, UiAction::QuickMenu) => "Menu",
            (Self::StandardAbxy, UiAction::Skip) => "Menu",
            (Self::StandardAbxy, UiAction::Save) => "RB",
            (Self::StandardAbxy, UiAction::Load) => "LB",
            (Self::StandardAbxy, UiAction::Screenshot) => "View",
            (Self::StandardAbxy, UiAction::RoomChat) => "View",

            (Self::ShapeButtons, UiAction::Navigate) => "D-Pad",
            (Self::ShapeButtons, UiAction::Select) => "Cross",
            (Self::ShapeButtons, UiAction::Back) => "Circle",
            (Self::ShapeButtons, UiAction::QuickMenu) => "Options",
            (Self::ShapeButtons, UiAction::Skip) => "Options",
            (Self::ShapeButtons, UiAction::Save) => "R1",
            (Self::ShapeButtons, UiAction::Load) => "L1",
            (Self::ShapeButtons, UiAction::Screenshot) => "Share",
            (Self::ShapeButtons, UiAction::RoomChat) => "Touchpad",

            (Self::ClassicSixButton, UiAction::Navigate) => "D-Pad",
            (Self::ClassicSixButton, UiAction::Select) => "A",
            (Self::ClassicSixButton, UiAction::Back) => "B",
            (Self::ClassicSixButton, UiAction::QuickMenu) => "ZR",
            (Self::ClassicSixButton, UiAction::Skip) => "Start",
            (Self::ClassicSixButton, UiAction::Save) => "R",
            (Self::ClassicSixButton, UiAction::Load) => "L",
            (Self::ClassicSixButton, UiAction::Screenshot) => "Capture",
            (Self::ClassicSixButton, UiAction::RoomChat) => "Z",
        }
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

/// Paint one vector glyph cap for `(glyph_set, action)` using pure
/// `egui::Painter` geometry (rounded keycap for `KeyboardMouse`, pill cap for
/// gamepad families).
pub fn paint_glyph_cap(ui: &mut Ui, glyph_set: InputGlyphSet, action: UiAction) -> Response {
    let text = glyph_set.cap_label(action);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), mono_medium(11.0), TEXT_SECONDARY);
    let pad_x = if glyph_set.is_gamepad() { 8.0 } else { 6.0 };
    let size = Vec2::new((galley.size().x + pad_x * 2.0).max(22.0), 20.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let radius = if glyph_set.is_gamepad() { 10 } else { 5 };
    ui.painter().rect(
        rect,
        CornerRadius::same(radius),
        RAISED,
        Stroke::new(1.0, HAIRLINE_STRONG),
        StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    ui.painter().galley(pos.min, galley, TEXT_SECONDARY);
    response
}

/// Paint a single-device-pure footer hint bar for `hints` using `glyph_set`.
pub fn draw_footer_hint_bar(ui: &mut Ui, glyph_set: InputGlyphSet, hints: &[UiActionHint<'_>]) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (idx, hint) in hints.iter().enumerate() {
            if idx > 0 {
                ui.add_space(6.0);
            }
            paint_glyph_cap(ui, glyph_set, hint.action);
            ui.label(
                RichText::new(hint.label)
                    .font(ui_regular(11.5))
                    .color(TEXT_MUTED),
            );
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

    const ALL_ACTIONS: [UiAction; 9] = [
        UiAction::Navigate,
        UiAction::Select,
        UiAction::Back,
        UiAction::QuickMenu,
        UiAction::Skip,
        UiAction::Save,
        UiAction::Load,
        UiAction::Screenshot,
        UiAction::RoomChat,
    ];

    #[test]
    fn quick_menu_and_skip_glyphs_match_spec_per_device_family() {
        assert_eq!(InputGlyphSet::KeyboardMouse.cap_label(UiAction::QuickMenu), "F1");
        assert_eq!(InputGlyphSet::StandardAbxy.cap_label(UiAction::QuickMenu), "Menu");
        assert_eq!(InputGlyphSet::ShapeButtons.cap_label(UiAction::QuickMenu), "Options");
        assert_eq!(InputGlyphSet::ClassicSixButton.cap_label(UiAction::QuickMenu), "ZR");

        assert_eq!(InputGlyphSet::KeyboardMouse.cap_label(UiAction::Skip), "Esc");
        assert_eq!(InputGlyphSet::StandardAbxy.cap_label(UiAction::Skip), "Menu");
        assert_eq!(InputGlyphSet::ShapeButtons.cap_label(UiAction::Skip), "Options");
        assert_eq!(InputGlyphSet::ClassicSixButton.cap_label(UiAction::Skip), "Start");
    }

    #[test]
    fn glyph_sets_stay_single_device_pure_and_ascii_only() {
        let kb_only = ["F1", "F5", "F9", "F12", "Esc", "Enter", "Tab", "Arrows"];
        let pad_only = ["D-Pad", "ZR", "Options", "Cross", "Circle", "RB", "LB", "R1", "L1"];

        for set in ALL_SETS {
            for action in ALL_ACTIONS {
                let cap = set.cap_label(action);
                assert!(!cap.is_empty());
                assert!(cap.is_ascii(), "{set:?} {action:?} emitted non-ASCII cap {cap:?}");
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
    fn footer_hint_bar_paints_cleanly_for_every_glyph_set() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let hints = [
            UiActionHint::new(UiAction::Navigate, "Navigate"),
            UiActionHint::new(UiAction::Select, "Select"),
            UiActionHint::new(UiAction::Back, "Back"),
        ];
        for set in ALL_SETS {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_footer_hint_bar(ui, set, &hints);
                });
            });
            output.textures_delta.clear();
            assert!(
                !output.shapes.is_empty(),
                "expected painted shapes for {set:?}"
            );
        }
    }
}
