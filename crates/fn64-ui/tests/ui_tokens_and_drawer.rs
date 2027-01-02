use egui::{Pos2, Rect, Stroke, StrokeKind};
use fn64_ui::couch::glyphs::{InputGlyphSet, UiAction};
use fn64_ui::couch::{
    ControlsState, CouchCommand, CouchUi, GameSnapshot, RoomInfo, UiScaleMode, FOCUS_RING,
};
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

fn find_label_rect(frame: &fn64_ui::couch::CouchFrame, needle: &str) -> Option<(Rect, Rect)> {
    for clipped in &frame.full_output.shapes {
        if let egui::epaint::Shape::Text(text) = &clipped.shape {
            if text.galley.text() == needle {
                return Some((text.visual_bounding_rect(), clipped.clip_rect));
            }
        }
    }
    None
}

fn has_focus_ring_near(
    frame: &fn64_ui::couch::CouchFrame,
    target: Rect,
    expected_width: f32,
) -> bool {
    frame.full_output.shapes.iter().any(|clipped| {
        matches!(
            &clipped.shape,
            egui::epaint::Shape::Rect(r)
                if r.stroke == Stroke::new(expected_width, FOCUS_RING)
                    && r.stroke_kind == StrokeKind::Outside
                    && r.rect.contains_rect(target)
                    && r.rect.height() <= 64.0
        )
    })
}

fn click_pos(ui: &mut CouchUi, pos: Pos2, snap: &GameSnapshot<'_>) {
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let mut down = ui.run_game((1280, 720), 1.0, snap);
    down.full_output.textures_delta.clear();
    ui.push_event(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let mut up = ui.run_game((1280, 720), 1.0, snap);
    up.full_output.textures_delta.clear();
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

#[test]
fn couch_ui_tv_scale_mode_activates_2pt_focus_ring_while_compact_and_couch_keep_1_5pt() {
    let snap = GameSnapshot {
        game_title: Some("Sample Cartridge"),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..GameSnapshot::default()
    };
    // CouchUi explicitly propagates UiScaleMode into egui::Context, so TV mode
    // paints a 2.0 pt focus ring and Compact/Couch keep 1.5 pt across BOTH
    // integer (1.0x, 2.0x) and fractional (1.5x, 1.75x) OS display scales.
    for (mode, viewport, os_scale, expected_w) in [
        (UiScaleMode::Compact, (1280, 720), 1.0, 1.5),
        (UiScaleMode::Couch, (1280, 720), 1.0, 1.5),
        (UiScaleMode::Tv, (1280, 720), 1.0, 2.0),
        (UiScaleMode::Compact, (1920, 1080), 1.5, 1.5),
        (UiScaleMode::Couch, (1920, 1080), 1.5, 1.5),
        (UiScaleMode::Tv, (2240, 1260), 1.75, 2.0),
        (UiScaleMode::Compact, (2560, 1440), 2.0, 1.5),
        (UiScaleMode::Couch, (2560, 1440), 2.0, 1.5),
        (UiScaleMode::Tv, (2560, 1440), 2.0, 2.0),
    ] {
        let mut ui = CouchUi::new();
        ui.set_ui_scale_mode(mode);
        ui.set_quick_drawer_open(true);
        let mut f1 = ui.run_game(viewport, os_scale, &snap);
        f1.full_output.textures_delta.clear();
        let mut f2 = ui.run_game(viewport, os_scale, &snap);
        let (resume_rect, _) =
            find_label_rect(&f2, "Resume").expect("Resume label must be painted");
        let has_expected = has_focus_ring_near(&f2, resume_rect, expected_w);
        f2.full_output.textures_delta.clear();
        assert!(
            has_expected,
            "{mode:?} @ {os_scale}x: expected {expected_w}pt FOCUS_RING around Resume {resume_rect:?}"
        );
    }
}

#[test]
fn leave_match_first_frame_shows_stay_focus_ring_and_handles_rapid_confirm() {
    let snap = GameSnapshot {
        in_match: true,
        glyph_set: InputGlyphSet::StandardAbxy,
        ..GameSnapshot::default()
    };

    // 1. Verify the VERY FIRST confirmation frame paints Stay's focus ring and stays unclipped.
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    let mut init = ui.run_game((1280, 720), 1.0, &snap);
    init.full_output.textures_delta.clear();
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Up);
    let mut on_footer = ui.run_game((1280, 720), 1.0, &snap);
    on_footer.full_output.textures_delta.clear();
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut activated = ui.run_game((1280, 720), 1.0, &snap);
    activated.full_output.textures_delta.clear();

    let mut first_confirm = ui.run_game((1280, 720), 1.0, &snap);
    let (stay_rect, stay_clip) =
        find_label_rect(&first_confirm, "Stay").expect("Stay must appear on first confirm frame");
    assert!(
        stay_clip.contains_rect(stay_rect),
        "Stay label {stay_rect:?} clipped by {stay_clip:?}"
    );
    assert!(
        has_focus_ring_near(&first_confirm, stay_rect, 1.5),
        "first confirmation frame must immediately paint Stay's focus ring"
    );
    first_confirm.full_output.textures_delta.clear();

    // 2. Rapid double-tap Activate (ZERO idle repaint frame between opening and confirming)
    // must immediately dismiss via Stay without leaving or reopening.
    let mut rapid_ui = CouchUi::new();
    rapid_ui.set_quick_drawer_open(true);
    let mut r_init = rapid_ui.run_game((1280, 720), 1.0, &snap);
    r_init.full_output.textures_delta.clear();
    let _ = rapid_ui.handle_gamepad_nav(GamepadNavEvent::Up);
    let mut r_footer = rapid_ui.run_game((1280, 720), 1.0, &snap);
    r_footer.full_output.textures_delta.clear();
    let _ = rapid_ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut r_open = rapid_ui.run_game((1280, 720), 1.0, &snap);
    r_open.full_output.textures_delta.clear();
    assert!(r_open.commands.is_empty());

    // Second Activate arrives BEFORE any idle repaint frame!
    let _ = rapid_ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut r_second = rapid_ui.run_game((1280, 720), 1.0, &snap);
    r_second.full_output.textures_delta.clear();
    assert!(
        r_second.commands.is_empty(),
        "rapid second Activate must select Stay, not emit {:?}",
        r_second.commands
    );
    let mut r_after = rapid_ui.run_game((1280, 720), 1.0, &snap);
    let after_texts = frame_text_sizes(&r_after);
    r_after.full_output.textures_delta.clear();
    assert!(
        rapid_ui.quick_drawer_open(),
        "rapid second Activate must dismiss via Stay and keep Quick Drawer open"
    );
    assert!(
        after_texts.iter().any(|(t, _)| t == "Resume"),
        "Quick Drawer root must remain visible after Stay dismissal"
    );
    assert!(
        !after_texts
            .iter()
            .any(|(t, _)| t == "Leave this online match and return to Library?"),
        "rapid second Activate must dismiss via Stay, not keep/reopen prompt"
    );
}

#[test]
fn leave_match_mouse_click_then_gamepad_confirm_dismisses_via_stay() {
    let snap = GameSnapshot {
        in_match: true,
        glyph_set: InputGlyphSet::StandardAbxy,
        ..GameSnapshot::default()
    };
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    let mut frame = ui.run_game((1280, 720), 1.0, &snap);
    let (leave_rect, _) = find_label_rect(&frame, "Leave Match").expect("footer Leave Match");
    frame.full_output.textures_delta.clear();

    // Open Leave Match with a mouse click (switches FocusGraph to Pointer mode).
    click_pos(&mut ui, leave_rect.center(), &snap);
    let mut confirm = ui.run_game((1280, 720), 1.0, &snap);
    assert!(find_label_rect(&confirm, "Stay").is_some());
    confirm.full_output.textures_delta.clear();

    // Now press Gamepad A / Confirm from Pointer mode -> must dismiss via Stay
    // AND keep the Quick Drawer open (never accidentally activating Resume)!
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut after = ui.run_game((1280, 720), 1.0, &snap);
    after.full_output.textures_delta.clear();
    assert!(
        after.commands.is_empty(),
        "mouse->gamepad Confirm must select Stay, not emit {:?}",
        after.commands
    );
    assert!(
        ui.quick_drawer_open(),
        "mouse->gamepad Confirm must activate Stay, not Resume (drawer closed unexpectedly)"
    );
    let mut settled = ui.run_game((1280, 720), 1.0, &snap);
    let settled_texts = frame_text_sizes(&settled);
    settled.full_output.textures_delta.clear();
    assert!(
        ui.quick_drawer_open(),
        "Quick Drawer must remain open after Stay dismissal"
    );
    assert!(
        settled_texts.iter().any(|(t, _)| t == "Resume"),
        "Quick Drawer root must stay visible after Stay dismissal: {settled_texts:?}"
    );
    assert!(
        !settled_texts
            .iter()
            .any(|(t, _)| t == "Leave this online match and return to Library?"),
        "mouse->gamepad Confirm must dismiss via Stay, not reopen prompt"
    );

    // 2. Same mouse->gamepad handoff with ZERO idle repaint frame between click
    // release and GamepadNavEvent::Activate (when PendingEguiFocus falls back to
    // Resume's real egui::Id before Stay's first paint): must still dismiss via
    // Stay and keep Quick Drawer open!
    let mut rapid_ui = CouchUi::new();
    rapid_ui.set_quick_drawer_open(true);
    let mut r_frame = rapid_ui.run_game((1280, 720), 1.0, &snap);
    let (r_leave_rect, _) = find_label_rect(&r_frame, "Leave Match").expect("footer Leave Match");
    r_frame.full_output.textures_delta.clear();

    click_pos(&mut rapid_ui, r_leave_rect.center(), &snap);
    // Immediately press Gamepad Activate BEFORE the confirmation prompt's first repaint!
    let _ = rapid_ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let mut r_after = rapid_ui.run_game((1280, 720), 1.0, &snap);
    r_after.full_output.textures_delta.clear();
    assert!(
        r_after.commands.is_empty(),
        "zero-repaint mouse->gamepad Confirm must select Stay, not emit {:?}",
        r_after.commands
    );
    assert!(
        rapid_ui.quick_drawer_open(),
        "zero-repaint mouse->gamepad Confirm must keep Quick Drawer open"
    );
    let mut r_settled = rapid_ui.run_game((1280, 720), 1.0, &snap);
    let r_settled_texts = frame_text_sizes(&r_settled);
    r_settled.full_output.textures_delta.clear();
    assert!(
        rapid_ui.quick_drawer_open(),
        "Quick Drawer must remain open after zero-repaint mouse->gamepad Stay dismissal"
    );
    assert!(
        r_settled_texts.iter().any(|(t, _)| t == "Resume"),
        "Quick Drawer root must remain visible: {r_settled_texts:?}"
    );
    assert!(
        !r_settled_texts
            .iter()
            .any(|(t, _)| t == "Leave this online match and return to Library?"),
        "zero-repaint mouse->gamepad Confirm must dismiss prompt via Stay, not leave it open"
    );
}

#[test]
fn online_keyboard_legend_with_long_ptt_binding_wraps_without_clipping() {
    let snap = GameSnapshot {
        game_title: Some("Online Arena"),
        glyph_set: InputGlyphSet::KeyboardMouse,
        in_match: true,
        room: Some(RoomInfo::default()),
        quick_chat_key_label: Some("Tab"),
        controls: Some(ControlsState {
            ptt_key_label: "R-Shift",
            ..ControlsState::default()
        }),
        ..GameSnapshot::default()
    };

    for mode in UiScaleMode::ALL {
        for viewport in [(1280, 720), (1920, 1080)] {
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.set_quick_drawer_open(true);
            let mut frame = ui.run_game(viewport, 1.0, &snap);
            for expected in [
                "Menu: Esc / F1",
                "Esc Resume",
                "Tab Quick Chat",
                "R-Shift Push-to-Talk",
            ] {
                let (rect, clip) = find_label_rect(&frame, expected).unwrap_or_else(|| {
                    panic!("{mode:?} {viewport:?}: missing {expected:?}")
                });
                assert!(
                    clip.contains_rect(rect),
                    "{mode:?} {viewport:?}: {expected:?} rect {rect:?} clipped by {clip:?}"
                );
            }
            let sizes = frame_text_sizes(&frame);
            for expected in [
                "Menu: Esc / F1",
                "Esc Resume",
                "Tab Quick Chat",
                "R-Shift Push-to-Talk",
            ] {
                assert!(
                    sizes.iter().any(|(t, s)| t == expected && *s >= 14.0),
                    "{mode:?} {viewport:?}: {expected:?} must be >= 14pt"
                );
            }
            frame.full_output.textures_delta.clear();
        }
    }
}
