use fn64_ui::couch::glyphs::{InputGlyphSet, UiAction};
use fn64_ui::couch::{CouchCommand, CouchUi, GameSnapshot};
use fn64_ui::GamepadNavEvent;

fn collect_text_sizes(shape: &egui::epaint::Shape, out: &mut Vec<(String, f32)>) {
    match shape {
        egui::epaint::Shape::Text(text) => {
            let size = text
                .galley
                .job
                .sections
                .first()
                .map_or(0.0, |s| s.format.font_id.size);
            out.push((text.galley.text().to_owned(), size));
        }
        egui::epaint::Shape::Vec(list) => {
            for s in list {
                collect_text_sizes(s, out);
            }
        }
        _ => {}
    }
}

fn frame_text_sizes(frame: &fn64_ui::couch::CouchFrame) -> Vec<(String, f32)> {
    let mut out = Vec::new();
    for clipped in &frame.full_output.shapes {
        collect_text_sizes(&clipped.shape, &mut out);
    }
    out
}

#[test]
fn glyphs_menu_gesture_reflects_real_home_and_hold_chords_across_devices() {
    assert_eq!(
        InputGlyphSet::KeyboardMouse.cap_label(UiAction::QuickMenu),
        "F1"
    );
    assert_eq!(InputGlyphSet::KeyboardMouse.menu_open_gesture(), "Esc / F1");

    for pad in [InputGlyphSet::StandardAbxy, InputGlyphSet::ShapeButtons] {
        let cap = pad.cap_label(UiAction::QuickMenu);
        assert_ne!(cap, "Menu", "{pad:?} must not claim single Menu press");
        assert_ne!(
            cap, "Options",
            "{pad:?} must not claim single Options press"
        );
        assert!(cap.contains("Home") && cap.contains("Start+Select"));
        assert_eq!(pad.menu_open_gesture(), "Home or Hold Start+Select");
    }

    let n64 = InputGlyphSet::ClassicSixButton;
    assert_ne!(n64.cap_label(UiAction::QuickMenu), "ZR");
    assert!(n64.cap_label(UiAction::QuickMenu).contains("L+Start"));
    assert_eq!(n64.menu_open_gesture(), "Home or Hold L+Start");
}

#[test]
fn in_game_side_rail_enforces_12pt_floor_14pt_legend_floor_and_accurate_menu_hint() {
    for (glyph_set, expected_menu_hint) in [
        (InputGlyphSet::KeyboardMouse, "Menu: Esc / F1"),
        (
            InputGlyphSet::StandardAbxy,
            "Menu: Home or Hold Start+Select",
        ),
        (
            InputGlyphSet::ShapeButtons,
            "Menu: Home or Hold Start+Select",
        ),
        (InputGlyphSet::ClassicSixButton, "Menu: Home or Hold L+Start"),
    ] {
        let mut ui = CouchUi::new();
        ui.set_quick_drawer_open(true);
        let snap = GameSnapshot {
            game_title: Some("Sample Cartridge"),
            glyph_set,
            ..GameSnapshot::default()
        };

        // Root view
        let mut root = ui.run_game((1280, 720), 1.0, &snap);
        let root_texts = frame_text_sizes(&root);
        root.full_output.textures_delta.clear();

        assert!(
            root_texts
                .iter()
                .any(|(text, size)| text == expected_menu_hint && *size >= 14.0),
            "{glyph_set:?}: expected {expected_menu_hint:?} at >=14pt in {root_texts:?}"
        );
        for (text, size) in &root_texts {
            assert!(
                *size >= 12.0,
                "{glyph_set:?} root rendered {text:?} below 12pt floor ({size}pt)"
            );
        }

        // Display subview footer legend also obeys 14pt floor and zero sub-12pt text.
        ui.open_display_subview();
        let mut display = ui.run_game((1280, 720), 1.0, &snap);
        let display_texts = frame_text_sizes(&display);
        display.full_output.textures_delta.clear();

        assert!(
            display_texts
                .iter()
                .any(|(text, size)| text == "Changes apply live" && *size >= 14.0),
            "{glyph_set:?}: expected display footer legend >=14pt in {display_texts:?}"
        );
        for (text, size) in &display_texts {
            assert!(
                *size >= 12.0,
                "{glyph_set:?} display rendered {text:?} below 12pt floor ({size}pt)"
            );
        }
    }
}

#[test]
fn leave_match_gamepad_activate_moves_focus_to_stay_and_never_reopens_on_confirm() {
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    let snap = GameSnapshot {
        in_match: true,
        glyph_set: InputGlyphSet::StandardAbxy,
        ..GameSnapshot::default()
    };

    let mut init = ui.run_game((1280, 720), 1.0, &snap);
    init.full_output.textures_delta.clear();

    // Navigate from Resume up-wrap to footer "Leave Match" and activate it.
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Up);
    let mut moved = ui.run_game((1280, 720), 1.0, &snap);
    moved.full_output.textures_delta.clear();

    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut activated = ui.run_game((1280, 720), 1.0, &snap);
    activated.full_output.textures_delta.clear();
    assert!(activated.commands.is_empty());

    // Repaint frame renders the confirmation prompt and immediately transfers focus to Stay.
    let mut confirm = ui.run_game((1280, 720), 1.0, &snap);
    let confirm_texts = frame_text_sizes(&confirm);
    confirm.full_output.textures_delta.clear();
    assert!(
        confirm_texts
            .iter()
            .any(|(t, _)| t == "Leave this online match and return to Library?"),
        "expected Leave Match confirmation prompt after activating footer Leave Match: {confirm_texts:?}"
    );
    assert!(confirm_texts.iter().any(|(t, _)| t == "Stay"));

    // Pressing A/Confirm immediately after opening Leave Match activates Stay and dismisses.
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut dismissed = ui.run_game((1280, 720), 1.0, &snap);
    dismissed.full_output.textures_delta.clear();
    assert!(
        dismissed.commands.is_empty(),
        "pressing Confirm right after opening Leave Match must select Stay, not emit {:?}",
        dismissed.commands
    );
    let mut post_dismiss = ui.run_game((1280, 720), 1.0, &snap);
    let post_dismiss_texts = frame_text_sizes(&post_dismiss);
    post_dismiss.full_output.textures_delta.clear();
    assert!(
        !post_dismiss_texts
            .iter()
            .any(|(t, _)| t == "Leave this online match and return to Library?"),
        "pressing Confirm right after opening Leave Match must dismiss via Stay, not reopen prompt"
    );

    // Confirming Leave Match explicitly still works when navigating left from Stay to Leave Match.
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Up);
    let mut back_to_footer = ui.run_game((1280, 720), 1.0, &snap);
    back_to_footer.full_output.textures_delta.clear();
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut reopened = ui.run_game((1280, 720), 1.0, &snap);
    reopened.full_output.textures_delta.clear();
    let mut settled = ui.run_game((1280, 720), 1.0, &snap);
    settled.full_output.textures_delta.clear();

    // Move focus from Stay -> Leave Match (previous button in the confirmation card).
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Left);
    let mut on_leave = ui.run_game((1280, 720), 1.0, &snap);
    on_leave.full_output.textures_delta.clear();
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut left = ui.run_game((1280, 720), 1.0, &snap);
    left.full_output.textures_delta.clear();
    assert_eq!(left.commands, [CouchCommand::ReturnToLibrary]);
}
