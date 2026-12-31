use egui::Pos2;
use fn64_ui::couch::{
    CouchCommand, CouchFrame, CouchUi, GameSnapshot, SaveStateBindings, SaveStates,
    SaveStatesAvailability, SlotCardState, StateSlot, ThumbnailImage, UndoBanner, FOCUS_RING,
    HAIRLINE_STRONG, THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH,
};
use fn64_ui::GamepadNavEvent;

/// Tall enough that the live preview, undo banner, and all four 160x120 slot
/// cards sit inside the drawer's scroll viewport without clipping at default Couch (1.25x).
const WINDOW: (u32, u32) = (1600, 1800);
const THUMB_BYTES: usize = (THUMBNAIL_WIDTH as usize) * (THUMBNAIL_HEIGHT as usize) * 4;

fn thumb(id: u64, rgba: &[u8; THUMB_BYTES]) -> ThumbnailImage<'_> {
    ThumbnailImage {
        id,
        width: THUMBNAIL_WIDTH,
        height: THUMBNAIL_HEIGHT,
        rgba,
    }
}

fn game_with_saves(save_states: Option<SaveStates<'_>>) -> GameSnapshot<'_> {
    GameSnapshot {
        fps: Some(60.0),
        save_states,
        ..GameSnapshot::default()
    }
}

fn run_single_frame(ui: &mut CouchUi, snapshot: &GameSnapshot<'_>) -> CouchFrame {
    let mut frame = ui.run_game(WINDOW, 1.0, snapshot);
    frame.full_output.textures_delta.clear();
    frame
}

/// Two frames: egui settles widget sizing on the first pass.
fn game_frame(ui: &mut CouchUi, snapshot: &GameSnapshot<'_>) -> CouchFrame {
    let first = run_single_frame(ui, snapshot);
    let mut frame = run_single_frame(ui, snapshot);
    frame.commands.splice(0..0, first.commands);
    frame
}

fn visit_text_shapes<'a>(shape: &'a egui::Shape, f: &mut impl FnMut(&'a egui::epaint::TextShape)) {
    match shape {
        egui::Shape::Text(text) => f(text),
        egui::Shape::Vec(shapes) => {
            for inner in shapes {
                visit_text_shapes(inner, f);
            }
        }
        _ => {}
    }
}

fn visit_rect_shapes<'a>(shape: &'a egui::Shape, f: &mut impl FnMut(&'a egui::epaint::RectShape)) {
    match shape {
        egui::Shape::Rect(rect) => f(rect),
        egui::Shape::Vec(shapes) => {
            for inner in shapes {
                visit_rect_shapes(inner, f);
            }
        }
        _ => {}
    }
}

/// True when the painted button at `pos` uses the Obsidian Cinema titanium-ivory CTA fill.
fn button_is_highlighted(frame: &CouchFrame, pos: Pos2) -> bool {
    const CTA_BG: egui::Color32 = egui::Color32::from_rgb(0xF4, 0xF6, 0xFA);
    let mut best: Option<(f32, egui::Color32)> = None;
    for clipped in &frame.full_output.shapes {
        visit_rect_shapes(&clipped.shape, &mut |rect| {
            if rect.rect.contains(pos) && rect.fill != egui::Color32::TRANSPARENT {
                let area = rect.rect.width() * rect.rect.height();
                if best.is_none_or(|(best_area, _)| area < best_area) {
                    best = Some((area, rect.fill));
                }
            }
        });
    }
    best.is_some_and(|(_, fill)| fill == CTA_BG)
}

/// True when the card enclosing `pos` carries the active slot `HAIRLINE_STRONG`
/// outline (distinct from keyboard/gamepad `FOCUS_RING`).
fn card_has_active_outline(frame: &CouchFrame, pos: Pos2) -> bool {
    let mut has_active_border = false;
    let mut has_focus_ring = false;
    for clipped in &frame.full_output.shapes {
        visit_rect_shapes(&clipped.shape, &mut |rect| {
            if rect.rect.contains(pos) {
                if rect.stroke.color == HAIRLINE_STRONG && rect.stroke.width >= 1.1 {
                    has_active_border = true;
                }
                if rect.stroke.color == FOCUS_RING && rect.stroke.width >= 1.4 {
                    has_focus_ring = true;
                }
            }
        });
    }
    has_active_border && !has_focus_ring
}

fn labels_matching(frame: &CouchFrame, expected: &str) -> Vec<Pos2> {
    let mut matches = Vec::new();
    for clipped in &frame.full_output.shapes {
        visit_text_shapes(&clipped.shape, &mut |shape| {
            if shape.galley.text() == expected {
                let center = shape.visual_bounding_rect().center();
                if clipped.clip_rect.contains(center) {
                    matches.push(center);
                }
            }
        });
    }
    matches
}

fn label(frame: &CouchFrame, text: &str) -> Option<Pos2> {
    labels_matching(frame, text).into_iter().next()
}

fn any_label_starts_with(frame: &CouchFrame, prefix: &str) -> bool {
    let mut found = false;
    for clipped in &frame.full_output.shapes {
        visit_text_shapes(&clipped.shape, &mut |shape| {
            if shape.galley.text().starts_with(prefix) {
                found = true;
            }
        });
    }
    found
}

fn slot_action_pos(frame: &CouchFrame, slot: StateSlot, action: &str) -> Pos2 {
    let header = format!("Slot {}", slot.label());
    let top_y = label(frame, &header)
        .unwrap_or_else(|| panic!("missing header {header:?}"))
        .y;
    let bottom_y = StateSlot::ALL
        .get(slot.index() + 1)
        .and_then(|next| label(frame, &format!("Slot {}", next.label())))
        .map_or(f32::INFINITY, |pos| pos.y);
    labels_matching(frame, action)
        .into_iter()
        .find(|pos| pos.y > top_y && pos.y < bottom_y)
        .unwrap_or_else(|| panic!("missing action {action:?} for {slot:?}"))
}

fn pointer_button(pos: Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

fn click_pos(ui: &mut CouchUi, pos: Pos2) {
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(pointer_button(pos, true));
    ui.push_event(pointer_button(pos, false));
}

fn click(ui: &mut CouchUi, frame: &CouchFrame, text: &str) {
    let pos = label(frame, text).unwrap_or_else(|| panic!("no label {text:?}"));
    click_pos(ui, pos);
}

fn click_slot_action(ui: &mut CouchUi, frame: &CouchFrame, slot: StateSlot, action: &str) {
    let pos = slot_action_pos(frame, slot, action);
    click_pos(ui, pos);
}

#[test]
fn empty_card_renders_placeholder_saves_and_disables_load() {
    let mut ui = CouchUi::new();
    ui.open_saves_subview();
    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        cards: [SlotCardState::Empty; 4],
        ..SaveStates::default()
    }));

    let frame = game_frame(&mut ui, &snapshot);
    assert!(label(&frame, "Empty").is_some());

    for slot in [StateSlot::One, StateSlot::Two] {
        click_slot_action(&mut ui, &frame, slot, "Save");
        assert_eq!(
            game_frame(&mut ui, &snapshot).commands,
            [CouchCommand::SaveState(slot)]
        );

        click_slot_action(&mut ui, &frame, slot, "Load");
        assert!(
            game_frame(&mut ui, &snapshot).commands.is_empty(),
            "Load on an empty slot ({slot:?}) must stay disabled"
        );
    }
}

#[test]
fn filled_card_with_thumbnail_renders_metadata_hover_tooltip_and_save_load() {
    let mut ui = CouchUi::new();
    ui.context().all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    ui.open_saves_subview();

    let pixels = [0x42_u8; THUMB_BYTES];
    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::Two,
        cards: [
            SlotCardState::Empty,
            SlotCardState::Filled {
                thumbnail: Some(thumb(7, &pixels)),
                relative_time: "4 min ago",
                absolute_time: "2026-12-23 14:42:19 UTC",
                play_time: Some("14m 05s"),
                loadable: true,
            },
            SlotCardState::Empty,
            SlotCardState::Empty,
        ],
        ..SaveStates::default()
    }));

    let frame = game_frame(&mut ui, &snapshot);
    assert!(label(&frame, "4 min ago").is_some());
    assert!(label(&frame, "Play 14m 05s").is_some());
    assert!(
        label(&frame, "No preview").is_none(),
        "a valid 160x120 thumbnail must paint the image rather than the placeholder"
    );
    assert!(
        label(&frame, "2026-12-23 14:42:19 UTC").is_none(),
        "absolute timestamp only appears when hovering relative_time"
    );

    let rel_pos = label(&frame, "4 min ago").expect("relative_time label");
    ui.push_event(egui::Event::PointerMoved(rel_pos));
    let hovered = game_frame(&mut ui, &snapshot);
    assert!(
        label(&hovered, "2026-12-23 14:42:19 UTC").is_some(),
        "hovering relative_time must show absolute_time tooltip"
    );

    click_slot_action(&mut ui, &frame, StateSlot::Two, "Save");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::SaveState(StateSlot::Two)]
    );

    click_slot_action(&mut ui, &frame, StateSlot::Two, "Load");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::LoadState(StateSlot::Two)]
    );
}

#[test]
fn legacy_filled_card_without_thumbnail_or_play_time_renders_no_preview_and_actions() {
    let mut ui = CouchUi::new();
    ui.open_saves_subview();
    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        cards: [
            SlotCardState::Empty,
            SlotCardState::Empty,
            SlotCardState::Filled {
                thumbnail: None,
                relative_time: "Yesterday",
                absolute_time: "2026-12-22 20:15:00 UTC",
                play_time: None,
                loadable: true,
            },
            SlotCardState::Empty,
        ],
        ..SaveStates::default()
    }));

    let frame = game_frame(&mut ui, &snapshot);
    assert!(label(&frame, "No preview").is_some());
    assert!(label(&frame, "Yesterday").is_some());
    assert!(!any_label_starts_with(&frame, "Play "));

    click_slot_action(&mut ui, &frame, StateSlot::Three, "Save");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::SaveState(StateSlot::Three)]
    );

    click_slot_action(&mut ui, &frame, StateSlot::Three, "Load");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::LoadState(StateSlot::Three)]
    );
}

#[test]
fn loading_card_renders_status_and_disables_save_and_load() {
    let mut ui = CouchUi::new();
    ui.open_saves_subview();
    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::Four,
        cards: [
            SlotCardState::Empty,
            SlotCardState::Empty,
            SlotCardState::Empty,
            SlotCardState::Loading {
                thumbnail: None,
                status: "Loading…",
            },
        ],
        ..SaveStates::default()
    }));

    let frame = game_frame(&mut ui, &snapshot);
    assert!(label(&frame, "Loading…").is_some());

    click_slot_action(&mut ui, &frame, StateSlot::Four, "Save");
    assert!(game_frame(&mut ui, &snapshot).commands.is_empty());

    click_slot_action(&mut ui, &frame, StateSlot::Four, "Load");
    assert!(game_frame(&mut ui, &snapshot).commands.is_empty());
}

#[test]
fn unavailable_card_lane_and_none_render_exact_reasons_without_commands() {
    let mut ui = CouchUi::new();
    ui.open_saves_subview();

    let card_reason = "Snapshot schema version unsupported.";
    let per_card = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        cards: [
            SlotCardState::Unavailable {
                reason: card_reason,
            },
            SlotCardState::Empty,
            SlotCardState::Empty,
            SlotCardState::Empty,
        ],
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &per_card);
    assert!(label(&frame, "Unavailable").is_some());
    assert!(label(&frame, card_reason).is_some());
    click_slot_action(&mut ui, &frame, StateSlot::One, "Save");
    assert!(game_frame(&mut ui, &per_card).commands.is_empty());
    click_slot_action(&mut ui, &frame, StateSlot::One, "Load");
    assert!(game_frame(&mut ui, &per_card).commands.is_empty());

    let lane_reason = "Lockstep session forbids local state snapshots.";
    let per_lane = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Unavailable {
            reason: lane_reason,
        },
        undo_banner: Some(UndoBanner {
            label: "Undid load",
            can_undo: true,
            can_redo: true,
            busy: false,
        }),
        undo_depth: 1,
        redo_depth: 1,
        history_note: Some("a note"),
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &per_lane);
    for hidden in ["Undo", "Redo", "a note"] {
        assert!(label(&frame, hidden).is_none(), "{hidden}");
    }
    assert!(label(&frame, "Save states unavailable").is_some());
    assert!(label(&frame, lane_reason).is_some());
    assert!(label(&frame, "SAVE SLOTS").is_none());
    assert!(label(&frame, "Save").is_none());
    assert!(label(&frame, "Load").is_none());
    assert!(frame.commands.is_empty());

    let default_reason = "Save states are not available in this session.";
    let none_snapshot = game_with_saves(None);
    let frame = game_frame(&mut ui, &none_snapshot);
    assert!(label(&frame, "Save states unavailable").is_some());
    assert!(label(&frame, default_reason).is_some());
    assert!(label(&frame, "SAVE SLOTS").is_none());
    assert!(label(&frame, "Save").is_none());
    assert!(label(&frame, "Load").is_none());
    assert!(frame.commands.is_empty());
}

#[test]
fn closed_drawer_does_zero_uploads_and_open_saves_tab_caches_thumbnails_by_id() {
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(false);

    let live_rgba = [0x11_u8; THUMB_BYTES];
    let slot_rgba = [
        [0x22_u8; THUMB_BYTES],
        [0x33_u8; THUMB_BYTES],
        [0x44_u8; THUMB_BYTES],
        [0x55_u8; THUMB_BYTES],
    ];
    let build_cards = || {
        [
            SlotCardState::Filled {
                thumbnail: Some(thumb(1, &slot_rgba[0])),
                relative_time: "1 min ago",
                absolute_time: "2026-12-23 14:41:00 UTC",
                play_time: Some("05m 00s"),
                loadable: true,
            },
            SlotCardState::Filled {
                thumbnail: Some(thumb(2, &slot_rgba[1])),
                relative_time: "2 min ago",
                absolute_time: "2026-12-23 14:40:00 UTC",
                play_time: Some("04m 00s"),
                loadable: true,
            },
            SlotCardState::Filled {
                thumbnail: Some(thumb(3, &slot_rgba[2])),
                relative_time: "3 min ago",
                absolute_time: "2026-12-23 14:39:00 UTC",
                play_time: Some("03m 00s"),
                loadable: true,
            },
            SlotCardState::Filled {
                thumbnail: Some(thumb(4, &slot_rgba[3])),
                relative_time: "4 min ago",
                absolute_time: "2026-12-23 14:38:00 UTC",
                play_time: Some("02m 00s"),
                loadable: true,
            },
        ]
    };

    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        live_preview: Some(thumb(100, &live_rgba)),
        live_play_time: Some("09m 30s"),
        cards: build_cards(),
        ..SaveStates::default()
    }));

    for _step in 0..5 {
        let frame = run_single_frame(&mut ui, &snapshot);
        assert!(frame.commands.is_empty());
        assert!(
            frame.full_output.shapes.is_empty(),
            "closed rail must not paint drawer widgets"
        );
        assert_eq!(ui.thumbnail_uploads(), 0);
    }

    ui.open_saves_subview();
    let opened = run_single_frame(&mut ui, &snapshot);
    assert!(opened.commands.is_empty());
    assert_eq!(ui.thumbnail_uploads(), 5);
    assert!(label(&opened, "NOW").is_some());
    assert!(label(&opened, "09m 30s").is_some());

    for _ in 0..5 {
        let frame = run_single_frame(&mut ui, &snapshot);
        assert!(frame.commands.is_empty());
        assert_eq!(ui.thumbnail_uploads(), 5);
    }

    let updated_live = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        live_preview: Some(thumb(101, &live_rgba)),
        live_play_time: Some("09m 31s"),
        cards: build_cards(),
        ..SaveStates::default()
    }));

    run_single_frame(&mut ui, &updated_live);
    assert_eq!(ui.thumbnail_uploads(), 6);

    run_single_frame(&mut ui, &updated_live);
    assert_eq!(ui.thumbnail_uploads(), 6);
}

#[test]
fn live_now_placeholder_other_tabs_and_malformed_thumbnails_do_not_upload() {
    let mut ui = CouchUi::new();
    let pixels = [0x77_u8; THUMB_BYTES];
    let bad_short = [0x77_u8; 16];

    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::Two,
        live_preview: None,
        cards: [
            SlotCardState::Filled {
                thumbnail: Some(ThumbnailImage {
                    id: 900,
                    width: THUMBNAIL_WIDTH,
                    height: THUMBNAIL_HEIGHT,
                    rgba: &bad_short,
                }),
                relative_time: "just now",
                absolute_time: "2026-12-23 14:50:00 UTC",
                play_time: None,
                loadable: true,
            },
            SlotCardState::Filled {
                thumbnail: Some(ThumbnailImage {
                    id: 901,
                    width: 0,
                    height: THUMBNAIL_HEIGHT,
                    rgba: &[],
                }),
                relative_time: "5 min ago",
                absolute_time: "2026-12-23 14:45:00 UTC",
                play_time: None,
                loadable: true,
            },
            SlotCardState::Empty,
            SlotCardState::Empty,
        ],
        ..SaveStates::default()
    }));

    // While open on Root or Display sub-panel, Saves thumbnails are untouched.
    ui.set_quick_drawer_open(true);
    let root_with_live = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        live_preview: Some(thumb(500, &pixels)),
        ..SaveStates::default()
    }));
    game_frame(&mut ui, &root_with_live);
    assert_eq!(ui.thumbnail_uploads(), 0);

    ui.open_saves_subview();
    let frame = game_frame(&mut ui, &snapshot);
    assert_eq!(
        ui.thumbnail_uploads(),
        0,
        "missing live_preview and malformed thumbnails must perform zero uploads"
    );
    assert_eq!(labels_matching(&frame, "No preview").len(), 2);
}

#[test]
fn undo_and_redo_banner_shows_buttons_hover_text_disables_while_busy_and_hides_when_none() {
    let mut ui = CouchUi::new();
    ui.context().all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    ui.open_saves_subview();

    // After a load (or restart with undo history): Undo shown, Redo hidden.
    let undo_only = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        undo_banner: Some(UndoBanner {
            label: "Loaded slot 2",
            can_undo: true,
            can_redo: false,
            busy: false,
        }),
        undo_depth: 1,
        redo_depth: 0,
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &undo_only);
    assert!(label(&frame, "Loaded slot 2").is_some());
    assert!(label(&frame, "Loaded slot 2 \u{b7}").is_none());
    assert!(label(&frame, "Undo").is_some());
    assert!(
        label(&frame, "Redo").is_none(),
        "Redo appears only when redo_depth > 0"
    );

    let undo_pos = label(&frame, "Undo").expect("Undo button");
    ui.push_event(egui::Event::PointerMoved(undo_pos));
    let hovered = game_frame(&mut ui, &undo_only);
    assert!(label(
        &hovered,
        "Step back to the previous state (1 undo step available)"
    )
    .is_some());

    click(&mut ui, &frame, "Undo");
    assert_eq!(
        game_frame(&mut ui, &undo_only).commands,
        [CouchCommand::UndoLoad]
    );

    // After an Undo with older history still available: BOTH Undo and Redo appear.
    let undo_and_redo = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        undo_banner: Some(UndoBanner {
            label: "Undid load",
            can_undo: true,
            can_redo: true,
            busy: false,
        }),
        undo_depth: 2,
        redo_depth: 1,
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &undo_and_redo);
    let label_pos = label(&frame, "Undid load").expect("Undid load label without trailing dot");
    assert!(label(&frame, "Undid load \u{b7}").is_none());
    let undo_btn = label(&frame, "Undo").expect("Undo button");
    let redo_btn = label(&frame, "Redo").expect("Redo button");
    assert!(
        (label_pos.y - undo_btn.y).abs() <= 1.5 && (label_pos.y - redo_btn.y).abs() <= 1.5,
        "Undid load ({label_pos:?}) must align vertically with Undo ({undo_btn:?}) and Redo ({redo_btn:?})"
    );

    // Verify Redo hover tooltip cleanly (without egui's post-click tooltip
    // suppression from the Undo click above).
    let mut redo_hover_ui = CouchUi::new();
    redo_hover_ui.context().all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    redo_hover_ui.open_saves_subview();
    let hover_frame = game_frame(&mut redo_hover_ui, &undo_and_redo);
    let redo_pos = label(&hover_frame, "Redo").expect("Redo button");
    redo_hover_ui.push_event(egui::Event::PointerMoved(redo_pos));
    let hovered = game_frame(&mut redo_hover_ui, &undo_and_redo);
    assert!(
        label(&hovered, "Step forward to the undone state (1 redo step available)").is_some()
    );

    click(&mut ui, &frame, "Redo");
    assert_eq!(
        game_frame(&mut ui, &undo_and_redo).commands,
        [CouchCommand::RedoLoad]
    );

    // Reached oldest entry: Undo hidden, Redo still shown.
    let redo_only = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        undo_banner: Some(UndoBanner {
            label: "Back to pre-load state",
            can_undo: false,
            can_redo: true,
            busy: false,
        }),
        undo_depth: 0,
        redo_depth: 2,
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &redo_only);
    assert!(label(&frame, "Back to pre-load state").is_some());
    assert!(label(&frame, "Back to pre-load state \u{b7}").is_none());
    assert!(label(&frame, "Undo").is_none());
    assert!(label(&frame, "Redo").is_some());

    // Restart banner ("Before your last load") has no trailing dot and aligns vertically.
    let restart = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        undo_banner: Some(UndoBanner {
            label: "Before your last load",
            can_undo: true,
            can_redo: false,
            busy: false,
        }),
        undo_depth: 1,
        redo_depth: 0,
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &restart);
    let restart_label = label(&frame, "Before your last load").expect("restart label");
    assert!(label(&frame, "Before your last load \u{b7}").is_none());
    let restart_undo = label(&frame, "Undo").expect("restart Undo");
    assert!(
        (restart_label.y - restart_undo.y).abs() <= 1.5,
        "Before your last load ({restart_label:?}) must align vertically with Undo ({restart_undo:?})"
    );

    // Busy transition disables Undo, Redo, and slot Load buttons.
    let busy = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        cards: [
            SlotCardState::Filled {
                thumbnail: None,
                relative_time: "just now",
                absolute_time: "2026-12-23 14:42:19 UTC",
                play_time: None,
                loadable: true,
            },
            SlotCardState::Empty,
            SlotCardState::Empty,
            SlotCardState::Empty,
        ],
        undo_banner: Some(UndoBanner {
            label: "Undid load",
            can_undo: true,
            can_redo: true,
            busy: true,
        }),
        undo_depth: 2,
        redo_depth: 1,
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &busy);
    click(&mut ui, &frame, "Undo");
    assert!(game_frame(&mut ui, &busy).commands.is_empty());
    click(&mut ui, &frame, "Redo");
    assert!(game_frame(&mut ui, &busy).commands.is_empty());
    click_slot_action(&mut ui, &frame, StateSlot::One, "Load");
    assert!(
        game_frame(&mut ui, &busy).commands.is_empty(),
        "slot Load must stay disabled while an undo/redo/load transition is pending"
    );

    // Banner hidden after next save.
    let cleared = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        undo_banner: None,
        undo_depth: 0,
        redo_depth: 0,
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &cleared);
    assert!(label(&frame, "Undo").is_none());
    assert!(label(&frame, "Redo").is_none());
}

#[test]
fn clicking_slot_header_selects_inactive_slot_and_gamepad_cycles_all_drawer_tabs() {
    let mut ui = CouchUi::new();
    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        ..SaveStates::default()
    }));

    // Open Command Rail on Root and cycle all 6 subviews forward and back.
    ui.set_quick_drawer_open(true);
    game_frame(&mut ui, &snapshot);
    assert!(!ui.in_quick_subview());

    for _ in 0..6 {
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert!(ui.in_quick_subview());
    }
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
    assert!(!ui.in_quick_subview());

    for _ in 0..6 {
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        assert!(ui.in_quick_subview());
    }
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
    assert!(!ui.in_quick_subview());

    ui.open_saves_subview();
    let frame = game_frame(&mut ui, &snapshot);
    click(&mut ui, &frame, "Slot 1");
    assert!(
        game_frame(&mut ui, &snapshot).commands.is_empty(),
        "clicking the already-active slot header does not re-emit SelectStateSlot"
    );

    click(&mut ui, &frame, "Slot 3");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::SelectStateSlot(StateSlot::Three)]
    );
}

#[test]
fn primary_button_highlighting_matches_occupied_empty_unloadable_and_loading_slots() {
    let mut ui = CouchUi::new();
    ui.open_saves_subview();

    // Idle drawer with all four slot kinds (active slot 1 occupied, inactive
    // slot 2 occupied, inactive slot 3 empty, inactive slot 4 unloadable).
    let idle = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        cards: [
            SlotCardState::Filled {
                thumbnail: None,
                relative_time: "1 min ago",
                absolute_time: "2026-12-23 14:41:00 UTC",
                play_time: Some("5m 00s"),
                loadable: true,
            },
            SlotCardState::Filled {
                thumbnail: None,
                relative_time: "2 min ago",
                absolute_time: "2026-12-23 14:40:00 UTC",
                play_time: None,
                loadable: true,
            },
            SlotCardState::Empty,
            SlotCardState::Filled {
                thumbnail: None,
                relative_time: "yesterday",
                absolute_time: "2026-12-22 14:00:00 UTC",
                play_time: None,
                loadable: false,
            },
        ],
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &idle);

    // Active slot 1 keeps its orange outline; inactive slots do not.
    assert!(card_has_active_outline(&frame, label(&frame, "Slot 1").unwrap()));
    assert!(!card_has_active_outline(&frame, label(&frame, "Slot 2").unwrap()));
    assert!(!card_has_active_outline(&frame, label(&frame, "Slot 3").unwrap()));
    assert!(!card_has_active_outline(&frame, label(&frame, "Slot 4").unwrap()));

    // Slot 1 (active, occupied, loadable): Save plain, Load highlighted; Save before Load.
    let s1_save = slot_action_pos(&frame, StateSlot::One, "Save");
    let s1_load = slot_action_pos(&frame, StateSlot::One, "Load");
    assert!(s1_save.x < s1_load.x, "button order stays Save then Load");
    assert!(!button_is_highlighted(&frame, s1_save));
    assert!(button_is_highlighted(&frame, s1_load));

    // Slot 2 (inactive, occupied, loadable): Save plain, Load highlighted.
    let s2_save = slot_action_pos(&frame, StateSlot::Two, "Save");
    let s2_load = slot_action_pos(&frame, StateSlot::Two, "Load");
    assert!(!button_is_highlighted(&frame, s2_save));
    assert!(button_is_highlighted(&frame, s2_load));

    // Slot 3 (inactive, empty): Save highlighted, Load plain.
    let s3_save = slot_action_pos(&frame, StateSlot::Three, "Save");
    let s3_load = slot_action_pos(&frame, StateSlot::Three, "Load");
    assert!(button_is_highlighted(&frame, s3_save));
    assert!(!button_is_highlighted(&frame, s3_load));

    // Slot 4 (occupied, unloadable): neither Save nor Load highlighted, but both stay enabled.
    let s4_save = slot_action_pos(&frame, StateSlot::Four, "Save");
    let s4_load = slot_action_pos(&frame, StateSlot::Four, "Load");
    assert!(!button_is_highlighted(&frame, s4_save));
    assert!(!button_is_highlighted(&frame, s4_load));
    click_pos(&mut ui, s4_load);
    assert_eq!(
        game_frame(&mut ui, &idle).commands,
        [CouchCommand::LoadState(StateSlot::Four)]
    );
    click_pos(&mut ui, s4_save);
    assert_eq!(
        game_frame(&mut ui, &idle).commands,
        [CouchCommand::SaveState(StateSlot::Four)]
    );

    // Active empty slot + loading slot: active empty highlights Save (and keeps
    // orange outline); loading slot highlights neither button and disables both.
    let loading = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        cards: [
            SlotCardState::Empty,
            SlotCardState::Loading {
                thumbnail: None,
                status: "Loading…",
            },
            SlotCardState::Empty,
            SlotCardState::Empty,
        ],
        ..SaveStates::default()
    }));
    let frame = game_frame(&mut ui, &loading);
    assert!(card_has_active_outline(&frame, label(&frame, "Slot 1").unwrap()));
    assert!(button_is_highlighted(&frame, slot_action_pos(&frame, StateSlot::One, "Save")));
    assert!(!button_is_highlighted(&frame, slot_action_pos(&frame, StateSlot::One, "Load")));
    assert!(!button_is_highlighted(&frame, slot_action_pos(&frame, StateSlot::Two, "Save")));
    assert!(!button_is_highlighted(&frame, slot_action_pos(&frame, StateSlot::Two, "Load")));
    click_slot_action(&mut ui, &frame, StateSlot::Two, "Save");
    assert!(game_frame(&mut ui, &loading).commands.is_empty());
    click_slot_action(&mut ui, &frame, StateSlot::Two, "Load");
    assert!(game_frame(&mut ui, &loading).commands.is_empty());
}

/// Kept steps that no button offers are explained even when there is no Undo.
#[test]
fn history_note_is_shown_without_an_undo_banner() {
    let mut ui = CouchUi::new();
    ui.open_saves_subview();
    let note = "1 Undo/Redo step can't load here.";
    let mut states = SaveStates {
        availability: SaveStatesAvailability::Available,
        history_note: Some(note),
        ..SaveStates::default()
    };
    let shown = game_with_saves(Some(states));
    let frame = game_frame(&mut ui, &shown);
    assert!(label(&frame, note).is_some());
    assert!(label(&frame, "Undo").is_none());

    states.history_note = None;
    let hidden = game_with_saves(Some(states));
    assert!(label(&game_frame(&mut ui, &hidden), note).is_none());
}

#[test]
fn active_slot_thumbnail_actual_bindings_and_restrictions_surface_in_couch_and_saves_tabs() {
    let mut ui = CouchUi::new();
    ui.context().all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });

    let pixels = [0x3A_u8; THUMB_BYTES];
    let rebound_note = "F5 is bound to A";
    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::Three,
        bindings: SaveStateBindings {
            save_key: None,
            load_key: Some("F9"),
            note: Some(rebound_note),
        },
        cards: [
            SlotCardState::Empty,
            SlotCardState::Empty,
            SlotCardState::Filled {
                thumbnail: Some(thumb(33, &pixels)),
                relative_time: "5 min ago",
                absolute_time: "2026-12-27 10:00:00 UTC",
                play_time: Some("12m 00s"),
                loadable: true,
            },
            SlotCardState::Empty,
        ],
        ..SaveStates::default()
    }));

    // Root menu previews the active slot without uploading thumbnails and shows honest active bindings.
    ui.set_quick_drawer_open(true);
    let root = game_frame(&mut ui, &snapshot);
    assert_eq!(
        ui.thumbnail_uploads(),
        0,
        "root menu must not upload slot thumbnails before drilling into Save States"
    );
    assert!(label(&root, "Slot 3").is_some());
    assert!(label(&root, "5 min ago").is_some());
    assert!(label(&root, "F9 Load").is_some());
    assert!(
        label(&root, "F5 Save").is_none(),
        "must not advertise F5 Save when F5 is rebound to controller input"
    );

    // Drilling into Save States uploads the slot 3 thumbnail and surfaces honest bindings.
    ui.open_saves_subview();
    let saves = game_frame(&mut ui, &snapshot);
    assert_eq!(ui.thumbnail_uploads(), 1);
    assert!(label(&saves, "\u{2014} / F9").is_some());
    assert!(label(&saves, "F5 / F9").is_none());

    // Hovering Save on Save States surfaces the conflict note instead of hardcoded "F5".
    let save_pos = slot_action_pos(&saves, StateSlot::Three, "Save");
    ui.push_event(egui::Event::PointerMoved(save_pos));
    let hovered = game_frame(&mut ui, &snapshot);
    assert!(label(&hovered, rebound_note).is_some());

    // Unavailable save states show honest restriction in both Root and Save States.
    let netplay_reason = "Save states are disabled during netplay.";
    let restricted = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Unavailable {
            reason: netplay_reason,
        },
        ..SaveStates::default()
    }));
    let restricted_frame = game_frame(&mut ui, &restricted);
    assert!(label(&restricted_frame, "Save states unavailable").is_some());
    assert!(label(&restricted_frame, netplay_reason).is_some());
}

#[test]
fn save_slot_separates_active_from_focus_ring_and_stacks_equal_height_actions_narrow() {
    fn unclipped_text_rects(
        frame: &fn64_ui::couch::CouchFrame,
        needle: &str,
    ) -> Vec<egui::Rect> {
        frame
            .full_output
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) if t.galley.text() == needle => Some(t.visual_bounding_rect()),
                _ => None,
            })
            .collect()
    }

    let mut ui = CouchUi::new();
    ui.open_saves_subview();
    let snapshot = game_with_saves(Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::One,
        cards: [
            SlotCardState::Filled {
                thumbnail: None,
                relative_time: "2 min ago",
                absolute_time: "2026-12-31 12:00:00 UTC",
                play_time: Some("04m 12s"),
                loadable: true,
            },
            SlotCardState::Empty,
            SlotCardState::Empty,
            SlotCardState::Empty,
        ],
        ..SaveStates::default()
    }));

    // Narrow 1280x720 at default Couch 1.25x puts the Save States card inner width below 280pt.
    let mut first = ui.run_game((1280, 720), 1.0, &snapshot);
    first.full_output.textures_delta.clear();
    let mut frame = ui.run_game((1280, 720), 1.0, &snapshot);
    frame.full_output.textures_delta.clear();

    // Active slot renders "Active" tag + HAIRLINE_STRONG border, NEVER FOCUS_RING when unfocused.
    assert_eq!(
        unclipped_text_rects(&frame, "Active").len(),
        1,
        "only the active slot should show the Active tag"
    );
    let slot1_pos = label(&frame, "Slot 1").expect("Slot 1 label");
    assert!(
        card_has_active_outline(&frame, slot1_pos),
        "active slot card must paint HAIRLINE_STRONG outline"
    );
    let focus_ring_strokes = frame
        .full_output
        .shapes
        .iter()
        .filter(|c| match &c.shape {
            egui::Shape::Rect(r) => {
                r.stroke.color == FOCUS_RING && r.rect.contains(slot1_pos) && r.rect.width() >= 180.0
            }
            _ => false,
        })
        .count();
    assert_eq!(
        focus_ring_strokes, 0,
        "active slot card must NOT reuse keyboard/gamepad FOCUS_RING stroke"
    );

    // No redundant "AUTO-SAVE" pill and no duplicate inner footer hint bar.
    assert!(
        unclipped_text_rects(&frame, "AUTO-SAVE").is_empty(),
        "redundant AUTO-SAVE pill must be removed"
    );

    // Responsive narrow Save/Load buttons on Slot 1 sit on one equal-height horizontal row.
    let save_pos = slot_action_pos(&frame, StateSlot::One, "Save");
    let load_pos = slot_action_pos(&frame, StateSlot::One, "Load");
    assert!(
        (save_pos.y - load_pos.y).abs() < 2.0,
        "Save ({save_pos:?}) and Load ({load_pos:?}) must share a horizontal row"
    );
    let find_btn_rect = |pos: Pos2| {
        frame.full_output.shapes.iter().find_map(|c| match &c.shape {
            egui::Shape::Rect(r)
                if r.rect.contains(pos) && r.rect.height() >= 30.0 && r.rect.height() <= 40.0 =>
            {
                Some(r.rect)
            }
            _ => None,
        })
    };
    let save_box = find_btn_rect(save_pos).expect("Slot 2 Save button rect");
    let load_box = find_btn_rect(load_pos).expect("Slot 2 Load button rect");
    assert!(
        (save_box.height() - load_box.height()).abs() < 1.0,
        "Save ({save_box:?}) and Load ({load_box:?}) must have equal heights"
    );
    assert!(
        (save_box.width() - load_box.width()).abs() < 2.0,
        "narrow stacked Save ({save_box:?}) and Load ({load_box:?}) must split full width equally"
    );
}
