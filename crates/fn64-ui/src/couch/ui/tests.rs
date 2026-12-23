use super::*;
use crate::couch::{
    ChatLine, CouchGame, CouchPort, EngineMode, ExportStatus, NativeStatus, PortOccupant, RoomInfo,
    SaveStates, SaveStatesAvailability, SlotCardState, StateSlot, Toast,
};

const WINDOW: (u32, u32) = (1600, 900);

const GAMES: [CouchGame<'static>; 2] = [
    CouchGame {
        id: "a",
        title: "Alpha Racer",
        detail: Some("NTSC"),
        content_hash: "01",
        native: NativeStatus::InstantReady,
    },
    CouchGame {
        id: "b",
        title: "Beta Quest",
        detail: None,
        content_hash: "02",
        native: NativeStatus::Unavailable,
    },
];

fn home() -> CouchHomeSnapshot<'static> {
    CouchHomeSnapshot {
        games: &GAMES,
        ports: [
            CouchPort {
                occupant: PortOccupant::Local,
                name: "Player one",
                ready: true,
                speaking: true,
                ping_ms: None,
            },
            CouchPort::default(),
            CouchPort::default(),
            CouchPort::default(),
        ],
        ..CouchHomeSnapshot::default()
    }
}

fn game() -> GameSnapshot<'static> {
    GameSnapshot {
        ports: home().ports,
        room: Some(RoomInfo { code: "ROOM-1" }),
        chat: &[ChatLine {
            author: "Guest",
            text: "hello there",
        }],
        fps: Some(60.0),
        ..GameSnapshot::default()
    }
}

/// Two frames: egui sizes some widgets on the first.
fn home_frame(ui: &mut CouchUi, snapshot: &CouchHomeSnapshot<'_>) -> CouchFrame {
    let mut first = ui.run_home(WINDOW, 1.0, snapshot);
    first.full_output.textures_delta.clear();
    let mut frame = ui.run_home(WINDOW, 1.0, snapshot);
    frame.full_output.textures_delta.clear();
    frame.commands.splice(0..0, first.commands);
    frame
}

fn game_frame(ui: &mut CouchUi, snapshot: &GameSnapshot<'_>) -> CouchFrame {
    let mut first = ui.run_game(WINDOW, 1.0, snapshot);
    first.full_output.textures_delta.clear();
    let mut frame = ui.run_game(WINDOW, 1.0, snapshot);
    frame.full_output.textures_delta.clear();
    frame.commands.splice(0..0, first.commands);
    frame
}

fn label(frame: &CouchFrame, text: &str) -> Option<Pos2> {
    frame
        .full_output
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(shape) if shape.galley.text() == text => {
                Some(shape.visual_bounding_rect().center())
            }
            _ => None,
        })
}

fn button(pos: Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

fn click(ui: &mut CouchUi, frame: &CouchFrame, text: &str) {
    let pos = label(frame, text).unwrap_or_else(|| panic!("no label {text:?}"));
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(button(pos, true));
    ui.push_event(button(pos, false));
}

#[test]
fn home_renders_brand_shelf_and_couch_bar_and_emits_hero_commands() {
    let mut ui = CouchUi::new();
    let frame = home_frame(&mut ui, &home());
    for text in [
        "fn64",
        "Library",
        "Multiplayer",
        "Add ROM",
        "Drop ROMs or a folder here",
        "Beta Quest",
        "Player one",
        "Local · Ready",
        "P4",
        "No controller",
    ] {
        assert!(label(&frame, text).is_some(), "missing {text:?}");
    }
    for (text, expected) in [
        ("Play Now", CouchCommand::Play { id: "a".into() }),
        (
            "Host 4P Online",
            CouchCommand::HostOnline { id: "a".into() },
        ),
        ("Open ROM...", CouchCommand::OpenRomDialog),
        ("Invite", CouchCommand::InvitePort { port: 2 }),
    ] {
        click(&mut ui, &frame, text);
        assert_eq!(home_frame(&mut ui, &home()).commands, [expected]);
    }
}

#[test]
fn gamepad_moves_the_shelf_and_plays_the_selected_game() {
    let mut ui = CouchUi::new();
    home_frame(&mut ui, &home());
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::Play { id: "b".into() }]
    );
    ui.handle_gamepad_nav(GamepadNavEvent::Right);
    ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::Play { id: "a".into() }],
        "the shelf wraps"
    );
    ui.handle_gamepad_nav(GamepadNavEvent::NextTab);
    assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
    ui.handle_gamepad_nav(GamepadNavEvent::PrevTab);
    ui.handle_gamepad_nav(GamepadNavEvent::PrevTab);
    assert_eq!(ui.home_tab(), HomeTab::AddRom);
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    assert_eq!(ui.home_tab(), HomeTab::Library);
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::Back));
}

#[test]
fn selection_follows_the_game_when_the_list_reorders() {
    let mut ui = CouchUi::new();
    home_frame(&mut ui, &home());
    assert!(ui.select_game("b"));
    let reordered = [GAMES[1], GAMES[0]];
    let snapshot = CouchHomeSnapshot {
        games: &reordered,
        ..home()
    };
    home_frame(&mut ui, &snapshot);
    ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    assert_eq!(
        home_frame(&mut ui, &snapshot).commands,
        [CouchCommand::Play { id: "b".into() }]
    );
}

#[test]
fn dropped_roms_emit_commands_and_other_files_are_refused() {
    let mut ui = CouchUi::new();
    ui.file_hovered();
    assert!(label(&home_frame(&mut ui, &home()), "Release to add").is_some());
    assert!(ui.file_dropped(PathBuf::from("/x/Game.Z64")));
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::RomDropped(PathBuf::from("/x/Game.Z64"))]
    );
    // At home it may be a folder of ROMs, which only the host can tell.
    assert!(ui.file_dropped(PathBuf::from("/x/ROMs")));
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::PathDropped(PathBuf::from("/x/ROMs"))]
    );

    game_frame(&mut ui, &game());
    assert!(!ui.file_dropped(PathBuf::from("/x/notes.txt")));
    assert!(game_frame(&mut ui, &game()).commands.is_empty());
    ui.select_drawer_tab(DrawerTab::VisualsAndMods);
    game_frame(&mut ui, &game());
    assert!(ui.file_dropped(PathBuf::from("/x/pack.zip")));
    assert_eq!(
        game_frame(&mut ui, &game()).commands,
        [CouchCommand::TexturePackDropped(PathBuf::from(
            "/x/pack.zip"
        ))]
    );
}

#[test]
fn drawer_paints_only_the_right_quarter_and_collapses_to_nothing() {
    let mut ui = CouchUi::new();
    let frame = game_frame(&mut ui, &game());
    for clipped in &frame.full_output.shapes {
        if clipped.shape.visual_bounding_rect().is_positive() {
            let painted = clipped
                .shape
                .visual_bounding_rect()
                .intersect(clipped.clip_rect);
            assert!(
                !painted.is_positive() || painted.left() >= 1200.0 - 1.0,
                "shape at {painted:?} overlaps the game"
            );
        }
    }
    for text in [
        "Couch",
        "Visuals & Mods",
        "Export",
        "Mute",
        "PTT",
        "hello there",
    ] {
        assert!(label(&frame, text).is_some(), "missing {text:?}");
    }
    assert!(label(&frame, "no save · 60 fps · Instant Play").is_some());

    ui.toggle_drawer();
    let frame = game_frame(&mut ui, &game());
    assert_eq!(frame.commands, [CouchCommand::SetDrawerOpen(false)]);
    assert!(label(&frame, "Couch").is_none());
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::Down));
}

#[test]
fn push_to_talk_is_held_and_released_even_when_the_drawer_closes() {
    let mut ui = CouchUi::new();
    let frame = game_frame(&mut ui, &game());
    let pos = label(&frame, "PTT").unwrap();
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(button(pos, true));
    assert_eq!(
        game_frame(&mut ui, &game()).commands,
        [CouchCommand::SetPushToTalk(true)]
    );
    ui.toggle_drawer();
    assert_eq!(
        game_frame(&mut ui, &game()).commands,
        [
            CouchCommand::SetPushToTalk(false),
            CouchCommand::SetDrawerOpen(false)
        ]
    );
}

#[test]
fn chat_sends_on_enter_and_only_inside_a_room() {
    let mut ui = CouchUi::new();
    let frame = game_frame(&mut ui, &game());
    click(&mut ui, &frame, "Message room...");
    game_frame(&mut ui, &game());
    assert!(ui.wants_keyboard_input());
    ui.push_event(egui::Event::Text("  gg  ".into()));
    game_frame(&mut ui, &game());
    ui.push_key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(
        game_frame(&mut ui, &game()).commands,
        [CouchCommand::SendChat("gg".into())]
    );

    let offline = GameSnapshot {
        room: None,
        chat: &[],
        ..game()
    };
    let frame = game_frame(&mut ui, &offline);
    assert!(label(&frame, "Join or host a room to chat.").is_some());
    click(&mut ui, &frame, "Copy Room Link");
    assert!(game_frame(&mut ui, &offline).commands.is_empty());
}

#[test]
fn visuals_and_export_controls_emit_commands() {
    let mut ui = CouchUi::new();
    ui.select_drawer_tab(DrawerTab::VisualsAndMods);
    let frame = game_frame(&mut ui, &game());
    for (text, expected) in [
        (
            "2×",
            CouchCommand::SetResolution(crate::couch::InternalResolution::Double),
        ),
        (
            "16:9",
            CouchCommand::SetAspect(crate::couch::GameAspect::SixteenNine),
        ),
        (
            "CRT Scanlines",
            CouchCommand::SetFilter(crate::couch::ViewFilter::CrtScanlines),
        ),
        ("V-Sync", CouchCommand::SetVsync(true)),
        ("Add Pack...", CouchCommand::AddTexturePackDialog),
    ] {
        click(&mut ui, &frame, text);
        assert_eq!(game_frame(&mut ui, &game()).commands, [expected]);
    }

    ui.select_drawer_tab(DrawerTab::Export);
    let frame = game_frame(&mut ui, &game());
    click(&mut ui, &frame, "Export Standalone App");
    assert!(
        game_frame(&mut ui, &game()).commands.is_empty(),
        "export is disabled until the host says it is ready"
    );
    click(&mut ui, &frame, "Local Native AOT");
    assert_eq!(
        game_frame(&mut ui, &game()).commands,
        [CouchCommand::SetEngineMode(EngineMode::LocalNativeAot)]
    );
    let ready = GameSnapshot {
        export: ExportStatus::Ready,
        ..game()
    };
    let frame = game_frame(&mut ui, &ready);
    click(&mut ui, &frame, "Export Standalone App");
    assert_eq!(
        game_frame(&mut ui, &ready).commands,
        [CouchCommand::ExportStandaloneApp]
    );
}

fn with_native(native: [NativeStatus<'static>; 2]) -> [CouchGame<'static>; 2] {
    std::array::from_fn(|index| CouchGame {
        native: native[index],
        ..GAMES[index]
    })
}

#[test]
fn the_shelf_shows_native_progress_and_offers_builds() {
    let mut ui = CouchUi::new();
    let games = with_native([NativeStatus::InstantReady; 2]);
    let idle = CouchHomeSnapshot {
        games: &games,
        ..home()
    };
    let frame = home_frame(&mut ui, &idle);
    assert!(label(&frame, "Instant Ready").is_some());
    click(&mut ui, &frame, "Compile Native");
    assert_eq!(
        home_frame(&mut ui, &idle).commands,
        [CouchCommand::CompileNative { id: "a".into() }]
    );
    let frame = home_frame(&mut ui, &idle);
    click(&mut ui, &frame, "Compile All Native");
    assert_eq!(
        home_frame(&mut ui, &idle).commands,
        [CouchCommand::CompileAllNative]
    );

    let games = with_native([NativeStatus::Compiling, NativeStatus::Queued]);
    let busy = CouchHomeSnapshot {
        games: &games,
        ..home()
    };
    let frame = home_frame(&mut ui, &busy);
    for text in [
        "Compiling Native…",
        "Queued",
        "2 native builds to go",
        "Play Now",
    ] {
        assert!(label(&frame, text).is_some(), "{text}");
    }
    assert!(label(&frame, "Compile Native").is_none());

    let games = with_native([
        NativeStatus::Failed {
            reason: "discovery rejected",
        },
        NativeStatus::Ready,
    ]);
    let done = CouchHomeSnapshot {
        games: &games,
        ..home()
    };
    let frame = home_frame(&mut ui, &done);
    assert!(label(&frame, "Native Failed: discovery rejected").is_some());
    assert!(label(&frame, "Native Ready").is_some());
    assert!(label(&frame, "Compile Native").is_some(), "retry");
}

#[test]
fn the_export_tab_compiles_then_restarts_into_native() {
    let mut ui = CouchUi::new();
    ui.select_drawer_tab(DrawerTab::Export);
    for (native, button) in [
        (NativeStatus::InstantReady, "Compile Native"),
        (NativeStatus::Ready, "Restart in Native"),
    ] {
        let snapshot = GameSnapshot { native, ..game() };
        let frame = game_frame(&mut ui, &snapshot);
        click(&mut ui, &frame, button);
        assert_eq!(
            game_frame(&mut ui, &snapshot).commands,
            [CouchCommand::SetEngineMode(EngineMode::LocalNativeAot)]
        );
    }
    let native = GameSnapshot {
        engine: EngineMode::LocalNativeAot,
        ..game()
    };
    let frame = game_frame(&mut ui, &native);
    assert!(label(&frame, "Compile Native").is_none());
}

#[test]
fn small_windows_keep_play_and_the_shelf_visible() {
    for size in [(800, 500), (800, 600), (1024, 640)] {
        let mut ui = CouchUi::new();
        for _ in 0..2 {
            ui.run_home(size, 1.0, &home())
                .full_output
                .textures_delta
                .clear();
        }
        let mut frame = ui.run_home(size, 1.0, &home());
        frame.full_output.textures_delta.clear();
        for text in ["Play Now", "Host 4P Online", "Beta Quest"] {
            let pos = label(&frame, text).unwrap_or_else(|| panic!("{size:?}: no {text:?}"));
            assert!(
                pos.x < size.0 as f32 && pos.y < size.1 as f32 - 76.0,
                "{size:?}: {text:?} hidden at {pos:?}"
            );
        }
    }
}

#[test]
fn a_long_chat_never_scrolls_the_players_away() {
    let lines: Vec<_> = (0..60)
        .map(|_| ChatLine {
            author: "Guest",
            text: "a line of chat",
        })
        .collect();
    let snapshot = GameSnapshot {
        chat: &lines,
        ..game()
    };
    let mut ui = CouchUi::new();
    for _ in 0..3 {
        game_frame(&mut ui, &snapshot);
    }
    let frame = game_frame(&mut ui, &snapshot);
    assert!(label(&frame, "Player one").is_some());
    assert!(label(&frame, "PTT").is_some());
}

#[test]
fn only_a_focused_text_field_takes_the_keyboard() {
    let mut ui = CouchUi::new();
    game_frame(&mut ui, &game());
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
    game_frame(&mut ui, &game());
    assert!(ui.context().memory(|memory| memory.focused()).is_some());
    assert!(!ui.wants_keyboard_input(), "a focused button is not typing");
}

#[test]
fn save_state_controls_act_on_the_active_slot() {
    let mut ui = CouchUi::new();
    ui.select_drawer_tab(DrawerTab::Saves);
    let mut snapshot = game();
    let frame = game_frame(&mut ui, &snapshot);
    assert!(label(&frame, "Save states unavailable").is_some());

    snapshot.save_states = Some(SaveStates {
        availability: SaveStatesAvailability::Available,
        active: StateSlot::Two,
        cards: [
            SlotCardState::Filled {
                thumbnail: None,
                relative_time: "just now",
                absolute_time: "2026-12-23 14:42:19 UTC",
                play_time: Some("1m 10s"),
                loadable: true,
            },
            SlotCardState::Empty,
            SlotCardState::Empty,
            SlotCardState::Empty,
        ],
        ..SaveStates::default()
    });
    let frame = game_frame(&mut ui, &snapshot);
    assert!(label(&frame, "SAVE SLOTS").is_some());
    assert!(label(&frame, "just now").is_some());
    assert!(label(&frame, "Play 1m 10s").is_some());
    click(&mut ui, &frame, "Slot 1");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::SelectStateSlot(StateSlot::One)]
    );
    click(&mut ui, &frame, "Load");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::LoadState(StateSlot::One)]
    );
}

#[test]
fn a_toast_centers_over_the_visible_game() {
    let mut ui = CouchUi::new();
    let mut snapshot = game();
    snapshot.toast = Some(Toast { text: "Saved Slot 1", failed: false });
    let x = |frame: &CouchFrame| label(frame, "Saved Slot 1").expect("toast").x;
    assert!((x(&game_frame(&mut ui, &snapshot)) - 600.0).abs() < 2.0);
    ui.set_drawer_open(false);
    assert!((x(&game_frame(&mut ui, &snapshot)) - 800.0).abs() < 2.0);
}
