use super::*;
use crate::couch::{
    ChatLine, CouchGame, CouchPort, EngineMode, ExportStatus, LaunchCard, LaunchRoute, LaunchStage,
    LinkQuality, LiveStats, MemberGame, NativeStatus, PortOccupant, RoomInfo, RoomMember,
    RoomNotice, RoomPhase, SaveStateBindings, SaveStates, SaveStatesAvailability, SlotCardState,
    StateSlot, Toast,
};

const WINDOW: (u32, u32) = (1600, 900);

const GAMES: [CouchGame<'static>; 2] = [
    CouchGame {
        id: "a",
        title: "Alpha Racer",
        raw_title: None,
        genre: Some("Racing"),
        year: None,
        developer: None,
        players: None,
        summary: None,
        detail: Some("NTSC"),
        disambiguator: None,
        content_hash: "01",
        native: NativeStatus::InstantReady,
        native_elapsed: None,
        recent: true,
        available: true,
        launch_route: LaunchRoute::Unknown,
        favorite: false,
        duplicate_count: 0,
        custom_cover: None,
        has_custom_cover: false,
    },
    CouchGame {
        id: "b",
        title: "Beta Quest",
        raw_title: None,
        genre: Some("Adventure"),
        year: None,
        developer: None,
        players: None,
        summary: None,
        detail: None,
        disambiguator: None,
        content_hash: "02",
        native: NativeStatus::Unavailable,
        native_elapsed: None,
        recent: false,
        available: true,
        launch_route: LaunchRoute::Unknown,
        favorite: false,
        duplicate_count: 0,
        custom_cover: None,
        has_custom_cover: false,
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
        room: Some(RoomInfo {
            code: "ROOM-1",
            ..RoomInfo::default()
        }),
        chat: &[ChatLine {
            author: "Guest",
            text: "hello there",
            seat: Some(2),
            received_at_unix_secs: 0,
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

fn open_home_menu(ui: &mut CouchUi, snapshot: &CouchHomeSnapshot<'_>, title: &str) -> CouchFrame {
    egui::Popup::close_all(ui.context());
    ui.home.options_open = false;
    if title == "Settings" {
        ui.select_home_tab(HomeTab::Settings);
        return home_frame(ui, snapshot);
    }
    if ui.home_tab() != HomeTab::Library {
        ui.select_home_tab(HomeTab::Library);
    }
    let frame = home_frame(ui, snapshot);
    click(ui, &frame, title);
    home_frame(ui, snapshot)
}

fn advanced_menu(ui: &mut CouchUi, snapshot: &CouchHomeSnapshot<'_>) -> CouchFrame {
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    open_home_menu(ui, snapshot, "Settings")
}

fn game_frame(ui: &mut CouchUi, snapshot: &GameSnapshot<'_>) -> CouchFrame {
    game_frame_at(ui, snapshot, WINDOW)
}

fn game_frame_at(ui: &mut CouchUi, snapshot: &GameSnapshot<'_>, size: (u32, u32)) -> CouchFrame {
    let mut first = ui.run_game(size, 1.0, snapshot);
    first.full_output.textures_delta.clear();
    let mut frame = ui.run_game(size, 1.0, snapshot);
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

fn click_last(ui: &mut CouchUi, frame: &CouchFrame, text: &str) {
    let pos = frame.full_output.shapes.iter().rev().find_map(|s| match &s.shape {
        egui::Shape::Text(t) if t.galley.text() == text => Some(t.visual_bounding_rect().center()),
        _ => None,
    }).unwrap();
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(button(pos, true));
    ui.push_event(button(pos, false));
}

fn click(ui: &mut CouchUi, frame: &CouchFrame, text: &str) {
    let pos = label(frame, text).unwrap_or_else(|| panic!("no label {text:?}"));
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(button(pos, true));
    ui.push_event(button(pos, false));
}

#[test]
fn home_invite_hint_fits_the_couch_field() {
    let mut ui = CouchUi::new();
    ui.select_home_tab(HomeTab::Multiplayer);
    ui.run_home((1920, 1080), 1.5, &home())
        .full_output
        .textures_delta
        .clear();
    let mut frame = ui.run_home((1920, 1080), 1.5, &home());
    frame.full_output.textures_delta.clear();
    assert!(frame.full_output.shapes.iter().any(|s| matches!(&s.shape,
        egui::Shape::Text(t) if t.galley.text() == "Enter code or paste invite link..." && !t.galley.elided
    )));
}

#[test]
fn gamepad_dock_pins_actions_below_live_stats_on_every_tab() {
    let mut ui = CouchUi::new();
    // Explicit 1.0x mode because this test passes 1.5 directly as the OS scale_factor.
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    let snapshot = GameSnapshot {
        glyph_set: InputGlyphSet::StandardAbxy,
        fps: Some(60.0),
        live_stats: Some(LiveStats {
            present_fps: Some(60.0),
            requested_scale: 4,
            actual_scale: 4,
            predicted_raster: Some((1280, 960)),
            graphics_backend: Some("Metal"),
            ..Default::default()
        }),
        ..game()
    };
    for (viewport, height) in [((1920, 1080), 720.0), ((1280, 720), 480.0)] {
        // Root pins gamepad legend at bottom.
        ui.set_quick_drawer_open(false);
        ui.set_quick_drawer_open(true);
        ui.drawer.quick_opened_at = None;
        let mut root_frame = ui.run_game(viewport, 1.5, &snapshot);
        root_frame.full_output.textures_delta.clear();
        for text in ["A Select", "B Resume"] {
            assert!(
                root_frame.full_output.shapes.iter().any(|shape| matches!(
                    &shape.shape,
                    egui::Shape::Text(t)
                        if t.galley.text() == text
                            && t.pos.y >= height - 40.0
                            && shape.clip_rect.contains_rect(t.visual_bounding_rect())
                )),
                "missing or clipped {text} on Root at {viewport:?}"
            );
        }

        // Display sub-panel pins 1-line live readout + gamepad legend at bottom.
        ui.open_display_subview();
        ui.drawer.quick_opened_at = None;
        let mut display_frame = ui.run_game(viewport, 1.5, &snapshot);
        display_frame.full_output.textures_delta.clear();
        for text in ["1280x960", "60.0 FPS", "Metal", "B Back", "Changes apply live"] {
            assert!(
                display_frame.full_output.shapes.iter().any(|shape| matches!(
                    &shape.shape,
                    egui::Shape::Text(t)
                        if t.galley.text() == text
                            && t.pos.y >= height - 76.0
                            && shape.clip_rect.contains_rect(t.visual_bounding_rect())
                )),
                "missing or clipped {text} on Display at {viewport:?}"
            );
        }
    }
}

#[test]
fn profile_picker_opens_from_the_player_chip_and_traps_activation() {
    use crate::couch::profile_picker::{Accent, ProfileAvatar, UserProfile};
    let players = [UserProfile {
        id: "default".into(),
        name: "Sky".into(),
        avatar: ProfileAvatar::default(),
        accent: Accent::Cobalt,
        created_at_epoch_s: 0,
    }];
    let snapshot = CouchHomeSnapshot {
        profiles: &players,
        active_player: Some("default"),
        ..home()
    };
    let mut ui = CouchUi::new();
    let frame = home_frame(&mut ui, &snapshot);
    click(&mut ui, &frame, "S");
    home_frame(&mut ui, &snapshot);
    let modal = home_frame(&mut ui, &snapshot);
    assert!(label(&modal, "Your Profile").is_some());
    assert!(label(&modal, "Online Room Preview").is_some());
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    let frame = home_frame(&mut ui, &snapshot);
    assert!(!frame
        .commands
        .iter()
        .any(|c| matches!(c, CouchCommand::Play { .. })));
}

#[test]
fn favorites_filter_launches_only_the_visible_game() {
    let mut games = GAMES;
    games[1].favorite = true;
    let snap = CouchHomeSnapshot {
        games: &games,
        ..home()
    };
    let mut ui = CouchUi::new();
    let frame = home_frame(&mut ui, &snap);
    click(&mut ui, &frame, "Favorites");
    let frame = home_frame(&mut ui, &snap);
    assert_eq!(ui.selected_game_id(), Some(games[1].id));
    click(&mut ui, &frame, "Play");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::Play {
            id: games[1].id.into()
        }]
    );
}

#[test]
fn home_renders_brand_shelf_and_couch_bar_and_emits_hero_commands() {
    let mut ui = CouchUi::new();
    let frame = home_frame(&mut ui, &home());
    for text in [
        "fn64",
        "Library",
        "Free Games",
        "Online",
        "Settings",
        "All",
        "Favorites",
        "Racing",
        "Adventure",
        "Beta Quest",
        "Add ROM",
        "Play",
        "Saves",
        "Options",
    ] {
        assert!(label(&frame, text).is_some(), "missing {text:?}");
    }
    click(&mut ui, &frame, "Play");
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::Play { id: "a".into() }]
    );
    click(&mut ui, &frame, "Saves");
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::ManageSaves { id: "a".into() }]
    );
    for (menu, text, expected) in [
        ("Add ROM", "Add ROM Folder...", CouchCommand::AddLibraryFolder),
        ("Add ROM", "Open ROM File...", CouchCommand::OpenRomDialog),
        (
            "Settings",
            "Fetch Box Art Automatically",
            CouchCommand::SetAutoFetchArt(!home().auto_fetch_art),
        ),
        ("Options", "Cold Boot", CouchCommand::ColdBoot { id: "a".into() }),
        (
            "Options",
            "Manage Saves & Cheats",
            CouchCommand::ManageSaves { id: "a".into() },
        ),
        (
            "Options",
            "Change Cover Art...",
            CouchCommand::ChooseCustomCover { id: "a".into() },
        ),
    ] {
        let actions = open_home_menu(&mut ui, &home(), menu);
        click(&mut ui, &actions, text);
        assert_eq!(home_frame(&mut ui, &home()).commands, [expected], "{text}");
    }
    egui::Popup::close_all(ui.context());
    ui.home.options_open = false;
    let frame = home_frame(&mut ui, &home());
    click(&mut ui, &frame, "Online");
    let online = home_frame(&mut ui, &home());
    assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
    assert!(online.commands.is_empty());
    assert!(label(&online, "Invite").is_none());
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
    // LB/RB switches top-level Home tabs consistently (Library -> Free Games -> Online -> Settings -> Library),
    // never hijacking Library genre filters.
    ui.handle_gamepad_nav(GamepadNavEvent::NextTab);
    assert!(ui.free_games_modal_open());
    assert_eq!(ui.home.filter, crate::couch::home::LibraryFilter::All);
    ui.handle_gamepad_nav(GamepadNavEvent::NextTab);
    assert!(!ui.free_games_modal_open());
    assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
    ui.handle_gamepad_nav(GamepadNavEvent::NextTab);
    assert_eq!(ui.home_tab(), HomeTab::Settings);
    ui.handle_gamepad_nav(GamepadNavEvent::NextTab);
    assert_eq!(ui.home_tab(), HomeTab::Library);
    // Outside Library (when not in an active room), Back unwinds cleanly to Library.
    ui.select_home_tab(HomeTab::Multiplayer);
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
    assert!(ui.file_dropped(PathBuf::from("/x/game.ZiP")));
    assert_eq!(
        game_frame(&mut ui, &game()).commands,
        [CouchCommand::RomDropped(PathBuf::from("/x/game.ZiP"))]
    );
    assert!(!ui.file_dropped(PathBuf::from("/x/pack.7z")));
    assert!(game_frame(&mut ui, &game()).commands.is_empty());
}

#[test]
fn drawer_paints_only_the_right_quarter_and_collapses_to_nothing() {
    let mut ui = CouchUi::new();
    // Games start full-bleed with zero rail painted until opened.
    let closed = game_frame(&mut ui, &game());
    assert!(label(&closed, "Resume").is_none());
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::Down));

    // Open the unified overlaid 320px right-edge Command Rail (with 64px right-edge vignette).
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let frame = game_frame(&mut ui, &game());
    for clipped in &frame.full_output.shapes {
        if clipped.shape.visual_bounding_rect().is_positive() {
            let painted = clipped
                .shape
                .visual_bounding_rect()
                .intersect(clipped.clip_rect);
            assert!(
                !painted.is_positive() || painted.left() >= 960.0 - 65.0,
                "shape at {painted:?} overlaps the left game area beyond rail + vignette"
            );
        }
    }
    for text in [
        "Resume",
        "Save States",
        "Display",
        "Audio",
        "Controls",
        "Cheats",
        "Online Room",
        "Quit to Library",
    ] {
        assert!(label(&frame, text).is_some(), "missing {text:?}");
    }

    ui.toggle_drawer();
    let frame = game_frame(&mut ui, &game());
    assert_eq!(frame.commands, [CouchCommand::SetDrawerOpen(false)]);
    assert!(label(&frame, "Resume").is_none());
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::Down));
}

#[test]
fn push_to_talk_is_held_and_released_even_when_the_drawer_closes() {
    let mut ui = CouchUi::new();
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    ui.open_online_room_subview();
    ui.drawer.quick_opened_at = None;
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
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    ui.open_online_room_subview();
    ui.drawer.quick_opened_at = None;
    let frame = game_frame_at(&mut ui, &game(), (1600, 1200));
    click(&mut ui, &frame, "Message room...");
    game_frame_at(&mut ui, &game(), (1600, 1200));
    assert!(ui.wants_keyboard_input());
    ui.push_event(egui::Event::Text("  gg  ".into()));
    game_frame_at(&mut ui, &game(), (1600, 1200));
    ui.push_key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(
        game_frame_at(&mut ui, &game(), (1600, 1200)).commands,
        [CouchCommand::SendChat("gg".into())]
    );

    let offline = GameSnapshot {
        room: None,
        chat: &[],
        ..game()
    };
    let frame = game_frame_at(&mut ui, &offline, (1600, 1200));
    assert!(label(&frame, "Playing Solo").is_some());
    assert!(label(&frame, "Copy Room Link").is_none());
}

#[test]
fn drawer_visuals_aspect_selector_exposes_true_widescreen_and_fill_without_camera_profile() {
    let mut ui = CouchUi::new();
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let mut snap = game();
    snap.enhancements = Some(crate::couch::EnhancementsState {
        widescreen: crate::couch::FeatureAvailability::Available,
        ..Default::default()
    });
    let frame = game_frame(&mut ui, &snap);
    assert!(label(&frame, "4:3").is_some());
    assert!(label(&frame, "16:9").is_some());
    click(&mut ui, &frame, "16:9");
    assert_eq!(
        game_frame(&mut ui, &snap).commands,
        [CouchCommand::SetAspect(crate::couch::GameAspect::Wide16x9)]
    );
}

#[test]
fn drawer_visuals_actions_and_disabled_reasons() {
    fn game_frame(ui: &mut CouchUi, snapshot: &GameSnapshot<'_>) -> CouchFrame {
        game_frame_at(ui, snapshot, (1600, 4000))
    }

    use crate::couch::{
        EnhancementsState, FeatureAvailability, LocalTextures, TextureAction,
        TextureConflictItem, TextureInvalidItem, TextureMatchedItem, VisualPreset, VisualsState,
    };
    let mut ui = CouchUi::new();
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let matched = [TextureMatchedItem {
        hash: "0123456789abcdef0123456789abcdef",
        file_name: "0123456789abcdef0123456789abcdef.ktx2",
        format: "KTX2",
        width: 64,
        height: 64,
    }];
    let conflicts = [TextureConflictItem {
        hash: "0123456789abcdef0123456789abcdef",
        winner_file: "0123456789abcdef0123456789abcdef.ktx2",
        shadowed_file: "0123456789abcdef0123456789abcdef.png",
    }];
    let invalid = [TextureInvalidItem {
        file_name: "bad_key.png",
        category: "bad key",
        detail: "expected 32 lowercase hex digits",
    }];
    let mut snapshot = GameSnapshot {
        visuals: VisualsState {
            vsync: true,
            vsync_locked: Some("FIFO requires V-Sync."),
            camera: Some("21:9 camera active"),
            ..Default::default()
        },
        enhancements: Some(EnhancementsState {
            widescreen: FeatureAvailability::Available,
            studio_monitor_crt_availability: FeatureAvailability::Available,
            ..Default::default()
        }),
        motion: Some("120 Hz target / native motion"),
        fps: Some(119.5),
        textures: Some(LocalTextures {
            folder: "/folder",
            pack_name: Some("community_hd.rtz"),
            pack_format: Some("RT64 .rtz"),
            default_folder: false,
            dumps: "/folder/dumps",
            overrides_enabled: true,
            indexed: Some(2),
            loaded_on_gpu: 1,
            generation: 3,
            dumping: false,
            dumped_count: 5,
            skipped_existing_dumps: 1,
            dump_errors: 0,
            matched: &matched,
            matched_total: 2,
            invalid: &invalid,
            invalid_total: 1,
            conflicts: &conflicts,
            conflicts_total: 1,
            rejected_preview: true,
            drop_hovered: true,
            inactive_reason: Some("Replay inactive"),
            busy: false,
            message: Some("Reload rejected"),
            message_is_error: true,
            ..Default::default()
        }),
        can_restore: true,
        preset_message: Some("Changed overscan"),
        export: ExportStatus::Unavailable {
            reason: "No app packager",
        },
        ..game()
    };
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    let closed = game_frame(&mut ui, &snapshot);
    for text in [
        "Dump textures",
        "Import Pack…",
        "Pair Dump…",
        "2 indexed overrides (1 loaded) / gen 3",
    ] {
        assert!(label(&closed, text).is_none(), "{text}");
    }
    click(&mut ui, &closed, "More Display, Textures & Engine");
    let more_open = game_frame(&mut ui, &snapshot);
    click(&mut ui, &more_open, "Advanced");
    let frame = game_frame(&mut ui, &snapshot);
    for name in [
        "community_hd.rtz (RT64 .rtz)",
        "2 indexed overrides (1 loaded) / gen 3",
        "Couldn't load this pack. See Advanced for details.",
        "Drop folder, .zip, .rtz, or .nrm to load textures",
        "Dumped: 5 tiles / 1 existing",
        "Dumps in /folder/dumps",
        "Changed overscan",
        "No app packager",
    ] {
        assert!(label(&frame, name).is_some(), "{name}");
    }
    for (text, command) in [
        ("Crisp HD", CouchCommand::ApplyPreset(VisualPreset::CrispHd)),
        ("Remaster", CouchCommand::ApplyPreset(VisualPreset::Remaster)),
        ("Reset", CouchCommand::RestorePreset),
        (
            "Enable overrides",
            CouchCommand::Texture(TextureAction::SetOverridesEnabled(false)),
        ),
        (
            "Add Pack...",
            CouchCommand::Texture(TextureAction::AddPack),
        ),
        (
            "Choose Folder...",
            CouchCommand::Texture(TextureAction::ChooseFolder),
        ),
        (
            "Open Texture Folder",
            CouchCommand::Texture(TextureAction::OpenFolder),
        ),
        ("Copy Path", CouchCommand::Texture(TextureAction::CopyPath)),
        ("Reload", CouchCommand::Texture(TextureAction::Reload)),
        (
            "Use Default",
            CouchCommand::Texture(TextureAction::ResetFolder),
        ),
        (
            "Dump textures",
            CouchCommand::Texture(TextureAction::SetDump(true)),
        ),
    ] {
        click(&mut ui, &frame, text);
        assert_eq!(game_frame(&mut ui, &snapshot).commands, [command], "{text}");
    }
    snapshot.textures.as_mut().unwrap().busy = true;
    let frame = game_frame(&mut ui, &snapshot);
    click(&mut ui, &frame, "Reload");
    assert!(game_frame(&mut ui, &snapshot).commands.is_empty());
    click(&mut ui, &frame, "Cancel");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::Texture(TextureAction::Cancel)]
    );

    snapshot.textures.as_mut().unwrap().busy = false;
    let tall_frame = game_frame(&mut ui, &snapshot);
    for name in [
        "Last scan rejected - previous pack kept active.",
        "Invalid files (1)",
        "bad_key.png: bad key - expected 32 lowercase hex digits",
        "Format conflicts (1)",
        "0123456789abcdef0123456789abcdef.ktx2 shadows 0123456789abcdef0123456789abcdef.png",
        "Matched keys (2)",
        "0123456789ab... - KTX2 - 64x64",
        "+1 more matched",
    ] {
        assert!(label(&tall_frame, name).is_some(), "{name}");
    }
}

#[test]
fn m3_texture_import_and_nrm_preview_controls_emit_nested_texture_actions() {
    use crate::couch::{
        LocalTextures, TextureAction, TextureImportAction, TextureImportNrmInfo,
        TextureImportPreview, TextureImportRowItem,
    };
    let mut ui = CouchUi::new();
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;

    let import_rows = [TextureImportRowItem {
        source_path: "tex.png",
        category: "proven",
        target_key: Some("0123456789abcdef0123456789abcdef"),
        detail: "proven (RT64 v5) / 4x4",
    }];
    let nrm_info = TextureImportNrmInfo {
        id: "synth.pack",
        game_id: "SYNTH",
        version: "1.0.0",
        display_name: Some("Synthetic Pack"),
        authors: "Tester",
        dependencies: "",
        unknown_fields: "extra_key",
        metadata_only_reason: None,
    };
    let mut snapshot = game();
    snapshot.textures = Some(LocalTextures {
        folder: "/tmp/fn64/textures",
        default_folder: true,
        dumps: "/tmp/fn64/textures/dumps",
        overrides_enabled: true,
        indexed: Some(1),
        observed_tiles: 3,
        import_preview: Some(TextureImportPreview {
            job_id: 7,
            source_label: "synth.nrm",
            is_nrm: true,
            inspection_only: false,
            nrm_info: Some(nrm_info),
            proven_count: 1,
            unmatched_count: 1,
            rows: &import_rows,
            total_rows: 2,
            displayed_cap: 128,
            page_index: 0,
            page_count: 2,
            requires_subset_approval: true,
            subset_approved: true,
            can_confirm: true,
            confirm_blocked_reason: None,
            ..Default::default()
        }),
        ..Default::default()
    });

    ui.context().global_style_mut(|s| s.animation_time = 0.);
    let base = game_frame_at(&mut ui, &snapshot, (1600, 3600));
    assert!(label(&base, "Observed tiles (session): 3").is_none());
    click(&mut ui, &base, "More Display, Textures & Engine");
    let more = game_frame_at(&mut ui, &snapshot, (1600, 3600));
    click(&mut ui, &more, "Advanced");
    let frame = game_frame_at(&mut ui, &snapshot, (1600, 3600));
    for expected_label in [
        "Observed tiles (session): 3",
        "NRM IMPORT PREVIEW / Job #7",
        "synth.pack v1.0.0 / game_id: SYNTH",
        "Unknown fields (not granted): extra_key",
    ] {
        assert!(label(&frame, expected_label).is_some(), "{expected_label}");
    }
    for (btn, cmd) in [
        (
            "Import Pack...",
            CouchCommand::Texture(TextureAction::Import(
                TextureImportAction::ChooseSourceFolder,
            )),
        ),
        (
            "Inspect .nrm...",
            CouchCommand::Texture(TextureAction::Import(
                TextureImportAction::ChooseNrmArchive,
            )),
        ),
        (
            "Pair Dump...",
            CouchCommand::Texture(TextureAction::Import(
                TextureImportAction::ChooseManualPair,
            )),
        ),
        (
            "Next",
            CouchCommand::Texture(TextureAction::Import(TextureImportAction::NextPage)),
        ),
        (
            "Confirm Import",
            CouchCommand::Texture(TextureAction::Import(TextureImportAction::Confirm)),
        ),
        (
            "Cancel Import",
            CouchCommand::Texture(TextureAction::Import(TextureImportAction::Cancel)),
        ),
    ] {
        click(&mut ui, &frame, btn);
        let out = game_frame_at(&mut ui, &snapshot, (1600, 3600));
        assert_eq!(out.commands, [cmd], "{btn}");
    }
}

#[test]
fn visuals_and_export_controls_emit_commands() {
    use crate::couch::{EnhancementsState, FeatureAvailability};
    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let snap = GameSnapshot {
        enhancements: Some(EnhancementsState {
            widescreen: FeatureAvailability::Available,
            studio_monitor_crt_availability: FeatureAvailability::Available,
            ..Default::default()
        }),
        ..game()
    };
    let frame = game_frame_at(&mut ui, &snap, (1600, 2400));
    for (text, expected) in [
        (
            "2x",
            CouchCommand::SetResolution(crate::couch::InternalResolution::Double),
        ),
        (
            "16:9",
            CouchCommand::SetAspect(crate::couch::GameAspect::Wide16x9),
        ),
        ("Off", CouchCommand::SetMsaa(crate::MsaaMode::Off)),
        (
            "CRT Filter",
            CouchCommand::SetFilter(crate::couch::ViewFilter::StudioMonitorCrt),
        ),
    ] {
        click(&mut ui, &frame, text);
        assert_eq!(
            game_frame_at(&mut ui, &snap, (1600, 2400)).commands,
            [expected],
            "{text}"
        );
    }

    click(&mut ui, &frame, "More Display, Textures & Engine");
    let more = game_frame_at(&mut ui, &snap, (1600, 2400));
    click(&mut ui, &more, "Export Standalone App");
    assert!(
        game_frame_at(&mut ui, &snap, (1600, 2400)).commands.is_empty(),
        "export is disabled until the host says it is ready"
    );
    assert!(label(&more, "Instant Play").is_none());
    let ready = GameSnapshot {
        export: ExportStatus::Ready,
        ..snap
    };
    let frame = game_frame_at(&mut ui, &ready, (1600, 2400));
    click(&mut ui, &frame, "Export Standalone App");
    assert_eq!(
        game_frame_at(&mut ui, &ready, (1600, 2400)).commands,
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
    let frame = open_home_menu(&mut ui, &idle, "Options");
    assert!(label(&frame, "Needs Setup").is_some());
    assert!(label(&frame, "Instant Play").is_none());
    assert!(label(&frame, "Build Native").is_some());
    assert!(label(&frame, "No Native Build").is_none());
    click(&mut ui, &frame, "Build Native");
    assert_eq!(
        home_frame(&mut ui, &idle).commands,
        [CouchCommand::CompileNative { id: "a".into() }]
    );
    let frame = advanced_menu(&mut ui, &idle);
    click(&mut ui, &frame, "Compile All (2)");
    assert_eq!(
        home_frame(&mut ui, &idle).commands,
        [CouchCommand::CompileAllNative]
    );
    assert!(ui.build_queue_open());

    let games = with_native([NativeStatus::Compiling, NativeStatus::Queued]);
    let busy = CouchHomeSnapshot {
        games: &games,
        ..home()
    };
    let frame = open_home_menu(&mut ui, &busy, "Options");
    assert!(label(&frame, "Compiling...").is_some());
    assert!(label(&frame, "Play").is_some());
    assert!(label(&frame, "Build Native").is_none());
    click(&mut ui, &frame, "Stop Building");
    assert_eq!(
        home_frame(&mut ui, &busy).commands,
        [CouchCommand::StopNative { id: "a".into() }]
    );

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
    let frame = open_home_menu(&mut ui, &done, "Options");
    assert!(label(&frame, "Native build failed: discovery rejected").is_some());
    assert!(label(&frame, "Build Native").is_some(), "1-click retry");
    assert!(label(&frame, "Stop Building").is_none());
    assert!(ui.select_game("b"));
    let ready_frame = home_frame(&mut ui, &done);
    assert!(label(&ready_frame, "Ready").is_some());
}

#[test]
fn the_shelf_hides_instant_play_and_keeps_compatibility_fallback_in_per_game_settings() {
    use crate::couch::{GameSettingsModalState, SaveChipChoice};

    let mut ui = CouchUi::new();
    // Options popover never shows "Switch to Instant Play"; Declined still offers 1-click "Use Native".
    let ready_games = with_native([NativeStatus::Ready, NativeStatus::InstantReady]);
    let ready_shelf = CouchHomeSnapshot {
        games: &ready_games,
        ..home()
    };
    let frame = open_home_menu(&mut ui, &ready_shelf, "Options");
    assert!(label(&frame, "Switch to Instant Play").is_none());
    assert!(label(&frame, "Instant Play").is_none());
    assert!(label(&frame, "Use Native").is_none());

    let declined_games = with_native([NativeStatus::Declined, NativeStatus::InstantReady]);
    let declined_shelf = CouchHomeSnapshot {
        games: &declined_games,
        ..home()
    };
    let frame = open_home_menu(&mut ui, &declined_shelf, "Options");
    click(&mut ui, &frame, "Use Native");
    assert_eq!(
        home_frame(&mut ui, &declined_shelf).commands,
        [CouchCommand::ChooseEngine {
            id: "a".into(),
            mode: EngineMode::LocalNativeAot,
        }]
    );

    // Per-Game Settings tucks Compatibility Fallback inside "Advanced / Compatibility Fallback".
    for (native, expected_mode) in [
        (NativeStatus::Ready, EngineMode::InstantPlay),
        (NativeStatus::Declined, EngineMode::LocalNativeAot),
    ] {
        let mut gs_ui = CouchUi::new();
        let snap = CouchHomeSnapshot {
            game_settings: Some(GameSettingsModalState {
                game_id: "a",
                title: "Alpha Racer",
                raw_title: Some("ALPHA_RACER"),
                custom_title: None,
                genre: Some("Racing"),
                custom_genre: None,
                rom_sha256: Some("01"),
                save_chip: SaveChipChoice::Auto,
                detected_save_chip: None,
                save_file_summary: "No save files yet",
                in_room: false,
                cheats: None,
                notice: None,
                native,
                engine_unavailable_note: None,
            }),
            ..home()
        };
        let collapsed = home_frame_at(&mut gs_ui, &snap, (1280, 1200));
        assert!(label(&collapsed, "Advanced / Compatibility Fallback").is_some());
        assert!(label(&collapsed, "Use Compatibility Fallback").is_none());
        assert!(label(&collapsed, "Instant Play").is_none());
        click(&mut gs_ui, &collapsed, "Advanced / Compatibility Fallback");
        let expanded = home_frame_at(&mut gs_ui, &snap, (1280, 1200));
        assert!(label(&expanded, "Use Compatibility Fallback").is_some());
        click(&mut gs_ui, &expanded, "Use Compatibility Fallback");
        assert_eq!(
            home_frame_at(&mut gs_ui, &snap, (1280, 1200)).commands,
            [CouchCommand::ChooseEngine {
                id: "a".into(),
                mode: expected_mode,
            }]
        );
    }
}

#[test]
fn both_views_switch_automatic_builds_and_hide_the_switch_without_an_engine() {
    const SWITCH: &str = "Build native versions automatically";
    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    assert!(label(&open_home_menu(&mut ui, &home(), "Settings"), SWITCH).is_none());
    egui::Popup::close_all(ui.context());
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let base = game_frame_at(&mut ui, &game(), (1600, 2400));
    click(&mut ui, &base, "More Display, Textures & Engine");
    assert!(label(&game_frame_at(&mut ui, &game(), (1600, 2400)), SWITCH).is_none());
    for on in [true, false] {
        let expected = [CouchCommand::SetAutomaticNative(!on)];
        let snapshot = CouchHomeSnapshot {
            automatic_native: Some(on),
            ..home()
        };
        let frame = advanced_menu(&mut ui, &snapshot);
        click(&mut ui, &frame, SWITCH);
        assert_eq!(home_frame(&mut ui, &snapshot).commands, expected);
        let snapshot = GameSnapshot {
            automatic_native: Some(on),
            ..game()
        };
        let frame = game_frame_at(&mut ui, &snapshot, (1600, 2400));
        click(&mut ui, &frame, SWITCH);
        assert_eq!(
            game_frame_at(&mut ui, &snapshot, (1600, 2400)).commands,
            expected
        );
    }
}

#[test]
fn the_export_tab_compiles_then_restarts_into_native() {
    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let initial = game_frame_at(&mut ui, &game(), (1600, 2400));
    click(&mut ui, &initial, "More Display, Textures & Engine");
    for (native, button) in [
        (NativeStatus::InstantReady, "Compile Native"),
        (NativeStatus::Untried, "Compile Native"),
        (NativeStatus::Ready, "Restart in Native"),
        (NativeStatus::Declined, "Restart in Native"),
    ] {
        let snapshot = GameSnapshot { native, ..game() };
        let frame = game_frame_at(&mut ui, &snapshot, (1600, 2400));
        click(&mut ui, &frame, button);
        assert_eq!(
            game_frame_at(&mut ui, &snapshot, (1600, 2400)).commands,
            [CouchCommand::SetEngineMode(EngineMode::LocalNativeAot)]
        );
    }
    let native = GameSnapshot {
        engine: EngineMode::LocalNativeAot,
        ..game()
    };
    let frame = game_frame_at(&mut ui, &native, (1600, 2400));
    assert!(label(&frame, "Compile Native").is_none());
}

#[test]
fn a_ready_native_build_waits_until_the_match_is_left() {
    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let initial = game_frame_at(&mut ui, &game(), (1600, 2400));
    click(&mut ui, &initial, "More Display, Textures & Engine");
    let mut playing = GameSnapshot {
        native: NativeStatus::Ready,
        in_match: true,
        ..game()
    };
    let frame = game_frame_at(&mut ui, &playing, (1600, 2400));
    assert!(label(&frame, "Restart in Native").is_none());
    assert!(label(&frame, "Leave the match to restart in native.").is_some());
    assert!(label(&frame, "Instant Play").is_none());

    playing.in_match = false;
    let frame = game_frame_at(&mut ui, &playing, (1600, 2400));
    click(&mut ui, &frame, "Restart in Native");
    assert_eq!(
        game_frame_at(&mut ui, &playing, (1600, 2400)).commands,
        [CouchCommand::SetEngineMode(EngineMode::LocalNativeAot)]
    );
}

fn launch(stage: LaunchStage<'static>) -> CouchHomeSnapshot<'static> {
    CouchHomeSnapshot {
        launch: Some(LaunchCard {
            title: "Alpha Racer",
            stage,
        }),
        ..home()
    }
}

fn building(step: NativeStatus<'static>) -> CouchHomeSnapshot<'static> {
    launch(LaunchStage::Building {
        step,
        elapsed: std::time::Duration::from_secs(75),
    })
}

#[test]
fn a_waiting_game_shows_its_build_and_fallback_only_on_failure() {
    let mut ui = CouchUi::new();
    let compiling = building(NativeStatus::Compiling);
    let frame = home_frame(&mut ui, &compiling);
    for text in ["Alpha Racer", "Compiling...", "Elapsed 1:15"] {
        assert!(label(&frame, text).is_some(), "missing {text:?}");
    }
    for hidden in [
        "Compile All Native",
        "LIBRARY",
        "Try Again",
        "Play Now",
        "Instant Play",
        "Play in compatibility mode",
    ] {
        assert!(
            label(&frame, hidden).is_none(),
            "{hidden:?} is out of place"
        );
    }
    click(&mut ui, &frame, "Cancel");
    assert_eq!(
        home_frame(&mut ui, &compiling).commands,
        [CouchCommand::CancelLaunch]
    );

    click(&mut ui, &frame, "Online");
    home_frame(&mut ui, &compiling);
    assert_eq!(ui.home_tab(), HomeTab::Library);

    let stopped = launch(LaunchStage::Stopped {
        reason: "not supported yet",
    });
    let frame = home_frame(&mut ui, &stopped);
    for text in ["Native build could not finish for this game.", "Details"] {
        assert!(label(&frame, text).is_some(), "missing {text:?}");
    }
    assert!(label(&frame, "Instant Play").is_none());
    for (text, command) in [
        ("Try Again", CouchCommand::RetryLaunch),
        ("Play in compatibility mode", CouchCommand::PlayOnDynamic),
        ("Back", CouchCommand::CancelLaunch),
    ] {
        click(&mut ui, &frame, text);
        assert_eq!(home_frame(&mut ui, &stopped).commands, [command]);
    }
}

#[test]
fn a_gamepad_cannot_start_a_hidden_game_or_the_dynamic_engine_by_accident() {
    let mut ui = CouchUi::new();
    let compiling = building(NativeStatus::Compiling);
    home_frame(&mut ui, &compiling);
    // The press that started the game, once more.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
    assert_eq!(home_frame(&mut ui, &compiling).commands, []);
    assert_eq!(ui.home_tab(), HomeTab::Library);
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    let commands = home_frame(&mut ui, &compiling).commands;
    assert_eq!(commands, [CouchCommand::CancelLaunch]);

    // While compiling, gamepad navigation reaches Cancel and never triggers PlayOnDynamic.
    let mut reached = Vec::new();
    for _ in 0..8 {
        ui.handle_gamepad_nav(GamepadNavEvent::Right);
        home_frame(&mut ui, &compiling);
        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        reached.extend(home_frame(&mut ui, &compiling).commands);
    }
    assert!(
        reached.contains(&CouchCommand::CancelLaunch),
        "{reached:?}"
    );
    assert!(!reached.contains(&CouchCommand::PlayOnDynamic));
    assert!(!reached.contains(&CouchCommand::Play { id: "a".into() }));

    // When a build genuinely fails (Stopped), gamepad navigation can reach Compatibility Fallback.
    let stopped = launch(LaunchStage::Stopped {
        reason: "not supported yet",
    });
    let mut stopped_ui = CouchUi::new();
    home_frame(&mut stopped_ui, &stopped);
    let mut stopped_reached = Vec::new();
    for _ in 0..8 {
        stopped_ui.handle_gamepad_nav(GamepadNavEvent::Right);
        home_frame(&mut stopped_ui, &stopped);
        stopped_ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        stopped_reached.extend(home_frame(&mut stopped_ui, &stopped).commands);
    }
    assert!(
        stopped_reached.contains(&CouchCommand::PlayOnDynamic),
        "{stopped_reached:?}"
    );
}

#[test]
fn small_windows_keep_the_launch_buttons_visible() {
    let mut ui = CouchUi::new();
    let size = (640, 480);
    let snapshot = building(NativeStatus::TrialQueued);
    let mut first = ui.run_home(size, 1.0, &snapshot);
    first.full_output.textures_delta.clear();
    let mut frame = ui.run_home(size, 1.0, &snapshot);
    frame.full_output.textures_delta.clear();
    let at = label(&frame, "Cancel").expect("missing Cancel");
    assert!(at.x < 640.0 && at.y < 480.0 - 76.0, "Cancel at {at:?}");
    assert!(label(&frame, "Play Now").is_none());

    let stopped = launch(LaunchStage::Stopped {
        reason: "unsupported",
    });
    let mut stopped_ui = CouchUi::new();
    let mut s1 = stopped_ui.run_home(size, 1.0, &stopped);
    s1.full_output.textures_delta.clear();
    let mut s_frame = stopped_ui.run_home(size, 1.0, &stopped);
    s_frame.full_output.textures_delta.clear();
    for text in ["Back", "Try Again", "Play in compatibility mode"] {
        let (unclipped, clip) = find_unclipped_text_rect(&s_frame, text)
            .unwrap_or_else(|| panic!("missing {text:?}"));
        assert!(
            unclipped.left() >= 0.0
                && unclipped.right() <= 640.0
                && unclipped.bottom() <= 480.0
                && unclipped.left() >= clip.left() - 0.5
                && unclipped.right() <= clip.right() + 0.5,
            "{text:?} clipped on 640x480: unclipped={unclipped:?}, clip={clip:?}"
        );
    }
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
        for text in ["Play", "Options", "Beta Quest"] {
            let pos = label(&frame, text).unwrap_or_else(|| panic!("{size:?}: no {text:?}"));
            assert!(
                pos.x < size.0 as f32 && pos.y < size.1 as f32,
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
            seat: Some(2),
            received_at_unix_secs: 0,
        })
        .collect();
    let snapshot = GameSnapshot {
        chat: &lines,
        ..game()
    };
    let mut ui = CouchUi::new();
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    ui.open_online_room_subview();
    ui.drawer.quick_opened_at = None;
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
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    game_frame(&mut ui, &game());
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
    game_frame(&mut ui, &game());
    assert!(ui.context().memory(|memory| memory.focused()).is_some());
    assert!(!ui.wants_keyboard_input(), "a focused button is not typing");
}

#[test]
fn save_state_controls_act_on_the_active_slot() {
    let mut ui = CouchUi::new();
    ui.open_saves_subview();
    ui.drawer.quick_opened_at = None;
    let mut snapshot = game();
    let frame = game_frame_at(&mut ui, &snapshot, (1600, 1200));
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
    let frame = game_frame_at(&mut ui, &snapshot, (1600, 1200));
    assert!(label(&frame, "MANUAL SLOTS").is_some());
    assert!(label(&frame, "just now").is_some());
    assert!(label(&frame, "Play 1m 10s").is_some());
    click(&mut ui, &frame, "Slot 1");
    assert_eq!(
        game_frame_at(&mut ui, &snapshot, (1600, 1200)).commands,
        [CouchCommand::SelectStateSlot(StateSlot::One)]
    );
    click(&mut ui, &frame, "Load");
    assert_eq!(
        game_frame_at(&mut ui, &snapshot, (1600, 1200)).commands,
        [CouchCommand::LoadState(StateSlot::One)]
    );
}

#[test]
fn a_toast_centers_over_the_visible_game() {
    let mut ui = CouchUi::new();
    let mut snapshot = game();
    snapshot.toast = Some(Toast { text: "Saved Slot 1", failed: false });
    let x = |frame: &CouchFrame| label(frame, "Saved Slot 1").expect("toast").x;
    // Closed rail -> centered over full 1280pt logical width (1600px @ Couch 1.25x -> x = 640).
    assert!((x(&game_frame(&mut ui, &snapshot)) - 640.0).abs() < 2.0);
    // Open 320pt right-edge rail -> centered over left 960pt visible game (x = 480).
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    assert!((x(&game_frame(&mut ui, &snapshot)) - 480.0).abs() < 2.0);
}

#[test]
fn a_warning_stays_above_a_toast() {
    let mut ui = CouchUi::new();
    let mut snapshot = game();
    snapshot.warning = Some("Not saved");
    let alone = label(&game_frame(&mut ui, &snapshot), "Not saved").expect("warning");
    snapshot.toast = Some(Toast { text: "Saved Slot 1", failed: false });
    let frame = game_frame(&mut ui, &snapshot);
    let warning = label(&frame, "Not saved").expect("warning");
    let toast = label(&frame, "Saved Slot 1").expect("toast");
    assert_eq!(warning, alone);
    // Two pills of one line each, at least 32 points high.
    assert!(toast.y - warning.y > 32.0, "{warning:?} {toast:?}");
}

const MEMBERS: [RoomMember<'static>; 3] = [
    RoomMember {
        id: 0,
        name: "Avery",
        seat: Some(1),
        game: MemberGame::Ready,
        ping_ms: None,
        me: true,
        host: true,
        chat_muted: false,
        ready: false,
        region: None,
    },
    RoomMember {
        id: 1,
        name: "Blake",
        seat: Some(3),
        game: MemberGame::Missing,
        ping_ms: Some(34),
        me: false,
        host: false,
        chat_muted: false,
        ready: false,
        region: None,
    },
    RoomMember {
        id: 2,
        name: "Casey",
        seat: None,
        game: MemberGame::DifferentVersion,
        ping_ms: Some(51),
        me: false,
        host: false,
        chat_muted: false,
        ready: false,
        region: None,
    },
];

fn hosted() -> RoomInfo<'static> {
    RoomInfo {
        code: "ABC234",
        is_host: true,
        game: Some("Alpha Racer"),
        members: &MEMBERS,
        start_block: Some("Blake does not have this game."),
        ..RoomInfo::default()
    }
}

fn lobby(room: RoomInfo<'_>) -> CouchHomeSnapshot<'_> {
    CouchHomeSnapshot {
        room: Some(room),
        chat: &[
            ChatLine {
                author: "Blake",
                text: "one sec",
                seat: Some(3),
                received_at_unix_secs: 0,
            },
            ChatLine {
                author: "",
                text: "Casey joined.",
                seat: None,
                received_at_unix_secs: 0,
            },
        ],
        ..home()
    }
}

fn multiplayer_tab() -> CouchUi {
    let mut ui = CouchUi::new();
    ui.select_home_tab(HomeTab::Multiplayer);
    ui
}

#[test]
fn the_host_sees_every_seat_and_can_arrange_them() {
    let mut ui = multiplayer_tab();
    let snapshot = lobby(hosted());
    let frame = home_frame(&mut ui, &snapshot);
    for text in [
        "ABC234",
        "Alpha Racer",
        "Avery",
        "Host",
        "You",
        "E2EE",
        "Needs ROM",
        "34 ms",
        "Open seat",
        "Blake does not have this game.",
        "one sec",
        "Casey joined.",
        "Watching: Casey",
    ] {
        assert!(label(&frame, text).is_some(), "missing {text:?}");
    }
    // Zero redundant "Has game" / "ROM matched" clutter on ready seats.
    assert!(label(&frame, "Has game").is_none());

    // Open Blake's Peer Options tray (`100%`) to access host seat reassignment.
    click(&mut ui, &frame, "100%");
    let expanded = home_frame(&mut ui, &snapshot);
    for (text, expected) in [
        (
            "P1",
            Some(CouchCommand::AssignSeat {
                member: 1,
                seat: Some(1),
            }),
        ),
        ("Copy Invite Link", Some(CouchCommand::CopyRoomLink)),
        // Header Leave Room arms confirmation on first press and emits LeaveRoom on second.
        ("Leave Room", None),
        // Blocked while a seated member lacks the game.
        ("Start Match (2 Players)", None),
    ] {
        if text == "P1" {
            // Click the P1 button inside the Peer Options "Move:" row (last P1 label).
            click_last(&mut ui, &expanded, text);
        } else {
            click(&mut ui, &expanded, text);
        }
        let commands = home_frame(&mut ui, &snapshot).commands;
        assert_eq!(commands, Vec::from_iter(expected), "{text}");
    }
    // Re-arm and confirm Leave Room via 2-press guard.
    click(&mut ui, &expanded, "Leave Room");
    let armed_leave = home_frame(&mut ui, &snapshot);
    assert!(armed_leave.commands.is_empty());
    click(&mut ui, &armed_leave, "Confirm Leave");
    assert_eq!(
        home_frame(&mut ui, &snapshot).commands,
        [CouchCommand::LeaveRoom]
    );
    // Host can toggle own Ready state in lobby (Room Protocol v5).
    click(&mut ui, &expanded, "Ready Up");
    assert_eq!(
        home_frame(&mut ui, &snapshot).commands,
        [CouchCommand::SetReady(true)]
    );

    let ready = lobby(RoomInfo {
        start_block: None,
        ..hosted()
    });
    let frame = home_frame(&mut ui, &ready);
    click(&mut ui, &frame, "Start Match (2 Players)");
    assert_eq!(
        home_frame(&mut ui, &ready).commands,
        [CouchCommand::StartMatch]
    );
}

#[test]
fn a_guest_waits_for_the_host_and_seats_are_fixed_during_a_match() {
    let mut ui = multiplayer_tab();
    let guest = RoomInfo {
        is_host: false,
        start_block: None,
        ..hosted()
    };
    let frame = home_frame(&mut ui, &lobby(guest));
    assert!(label(&frame, "Waiting for host to start").is_some());
    for text in ["Start Match (2 Players)", "Change Game"] {
        assert!(label(&frame, text).is_none(), "{text:?} is the host's");
    }
    let playing = RoomInfo {
        phase: RoomPhase::Playing,
        ..guest
    };
    let frame = home_frame(&mut ui, &lobby(playing));
    for text in ["Invite", "Ready Up"] {
        assert!(label(&frame, text).is_none(), "{text:?} during a match");
    }
    click(&mut ui, &frame, "Leave Match");
    assert_eq!(
        home_frame(&mut ui, &lobby(playing)).commands,
        [CouchCommand::EndMatch]
    );
}

#[test]
fn the_lobby_chat_sends_and_keeps_focus() {
    let mut ui = multiplayer_tab();
    let snapshot = lobby(hosted());
    let frame = home_frame(&mut ui, &snapshot);
    click(&mut ui, &frame, "Message room...");
    home_frame(&mut ui, &snapshot);
    for text in ["gg", "again?"] {
        assert!(ui.wants_keyboard_input());
        ui.push_event(egui::Event::Text(text.into()));
        home_frame(&mut ui, &snapshot);
        ui.push_key(egui::Key::Enter, egui::Modifiers::NONE);
        assert_eq!(
            home_frame(&mut ui, &snapshot).commands,
            [CouchCommand::SendChat(text.into())]
        );
        home_frame(&mut ui, &snapshot);
    }
}

#[test]
fn match_notices_and_the_link_show_in_the_lobby_and_the_drawer() {
    let notices = [
        (
            RoomNotice::Desync {
                detail: "Casey's game differed at input 812.",
            },
            "Games went out of sync",
        ),
        (
            RoomNotice::RunnerGone {
                title: "Blake's game closed",
                detail: "P3 is idle.",
            },
            "Blake's game closed",
        ),
        (
            RoomNotice::Refused {
                detail: "Blake's game did not start.",
            },
            "The match did not start",
        ),
    ];
    for (notice, title) in notices {
        let room = RoomInfo {
            phase: RoomPhase::Playing,
            link: Some(LinkQuality {
                delay_ms: 50,
                ping_ms: 34,
            }),
            notice: Some(notice),
            ..hosted()
        };
        let mut ui = multiplayer_tab();
        let in_lobby = home_frame(&mut ui, &lobby(room));
        ui.open_online_room_subview();
        ui.drawer.quick_opened_at = None;
        let in_game = game_frame_at(
            &mut ui,
            &GameSnapshot {
                room: Some(room),
                ..game()
            },
            (1600, 1400),
        );
        assert!(label(&in_lobby, title).is_some(), "{title}");
        assert!(label(&in_lobby, "Input delay 3 frames (50 ms)").is_some());
        assert!(label(&in_lobby, "End Match").is_some());
        assert!(label(&in_game, title).is_some(), "{title}");
        assert!(label(&in_game, "Delay 50 ms / Ping 34 ms").is_some());
        assert!(label(&in_game, "End Match").is_some());
    }
}

#[test]
fn multiplayer_opens_public_directory_and_requires_explicit_listing() {
    let mut ui = multiplayer_tab();
    let frame = home_frame(&mut ui, &home());
    // Expand inline Create Room panel.
    click(&mut ui, &frame, "+  Create Room");
    let create = home_frame(&mut ui, &home());
    click(&mut ui, &create, "Invite Only");
    let private = home_frame(&mut ui, &home());
    click(&mut ui, &private, "Host Room");
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::HostOnline {
            id: "a".into(),
            private: true
        }]
    );
    let reopened = home_frame(&mut ui, &home());
    click(&mut ui, &reopened, "+  Create Room");
    let create2 = home_frame(&mut ui, &home());
    click(&mut ui, &create2, "Public");
    let listing = home_frame(&mut ui, &home());
    assert!(listing.commands.is_empty());
    click(&mut ui, &listing, "Host Room");
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::HostPublicRoom { id: "a".into() }]
    );

    // Public rooms render directly on the Online tab with Join button and zero room code clutter.
    let rooms = [crate::couch::OpenRoomItem {
        code: "ABC234",
        game_title: "Alpha Racer",
        host_name: "Guest",
        seated_count: 1,
        max_seats: 4,
        ping_ms: Some(24),
        region: Some("US-East"),
        library_match: true,
        voice_enabled: true,
        status: crate::couch::OpenRoomStatus::Joinable,
        ..Default::default()
    }];
    let direct_snap = CouchHomeSnapshot {
        open_rooms: &rooms,
        ..home()
    };
    let direct_frame = home_frame(&mut ui, &direct_snap);
    assert!(label(&direct_frame, "Alpha Racer").is_some());
    assert!(label(&direct_frame, "ABC234").is_none());
    assert!(label(&direct_frame, "Ready to Join").is_none());
    click_last(&mut ui, &direct_frame, "Join");
    assert_eq!(
        home_frame(&mut ui, &direct_snap).commands,
        [CouchCommand::JoinRoom {
            code: "ABC234".into()
        }]
    );

    // Legacy Join Modal also remains functional when opened directly (e.g. from FTUE).
    let snapshot = CouchHomeSnapshot {
        join_modal_open: true,
        open_rooms: &rooms,
        ..home()
    };
    let frame = home_frame(&mut ui, &snapshot);
    assert!(label(&frame, "ROM Match").is_some());
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
    let frame = home_frame(&mut ui, &snapshot);
    assert_eq!(ui.focus.active_zone(), Some(FocusZoneId::JOIN_MODAL));
    let join = frame.full_output.shapes.iter().rev().find_map(|shape| match &shape.shape {
        egui::Shape::Text(text) if text.galley.text() == "Join" => Some(text.visual_bounding_rect().center()),
        _ => None,
    }).expect("join action on the matching room");
    ui.push_event(egui::Event::PointerMoved(join));
    ui.push_event(button(join, true));
    ui.push_event(button(join, false));
    assert_eq!(
        home_frame(&mut ui, &snapshot).commands,
        [CouchCommand::JoinRoom {
            code: "ABC234".into()
        }]
    );
    assert_eq!(ui.home.join_modal.input, "ABC234");
}

fn painted_text(frame: &CouchFrame) -> Vec<&str> {
    fn collect<'a>(shape: &'a egui::Shape, texts: &mut Vec<&'a str>) {
        match shape {
            egui::Shape::Text(text) => texts.push(text.galley.text()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect(shape, texts);
                }
            }
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for clipped in &frame.full_output.shapes {
        collect(&clipped.shape, &mut texts);
    }
    texts
}

#[test]
fn private_invites_stay_masked_during_edits_and_submit_intact() {
    let prefix = "https://fn64.app/join/ABC234";
    // Neither digit occurs elsewhere in these frames, so even a single exposed glyph fails.
    let link = format!("{prefix}#key={}&psk={}", "9".repeat(64), "8".repeat(64));
    for (mut ui, hint, submit, modal) in [
        (
            multiplayer_tab(),
            "Enter code or paste invite link...",
            "Join",
            false,
        ),
        (
            CouchUi::new(),
            "Room code or invite link",
            "Join Room",
            true,
        ),
    ] {
        let snap = CouchHomeSnapshot {
            join_modal_open: modal,
            ..home()
        };
        let frame = home_frame(&mut ui, &snap);
        click(&mut ui, &frame, hint);
        home_frame(&mut ui, &snap);
        ui.push_event(egui::Event::Paste(link.clone()));
        let edit_frame = |ui: &mut CouchUi| {
            let mut first = ui.run_home(WINDOW, 1.0, &snap);
            first.full_output.textures_delta.clear();
            assert!(painted_text(&first).iter().all(|t| !t.contains(['9', '8'])));
            home_frame(ui, &snap)
        };
        let assert_masked = |frame: &CouchFrame, len| {
            let masked = format!("{prefix}#key={}&psk={}", "•".repeat(64), "•".repeat(len));
            let texts = painted_text(frame);
            assert!(
                texts.contains(&masked.as_str()),
                "unmasked or missing input in {hint}"
            );
            assert!(texts.iter().all(|t| !t.contains(['9', '8'])));
        };
        assert_masked(&edit_frame(&mut ui), 64);
        ui.push_key(egui::Key::Backspace, egui::Modifiers::NONE);
        assert_masked(&edit_frame(&mut ui), 63);
        ui.push_event(egui::Event::Text("8".into()));
        assert_masked(&edit_frame(&mut ui), 64);
        ui.push_key(egui::Key::A, egui::Modifiers::COMMAND);
        ui.push_key(egui::Key::Backspace, egui::Modifiers::NONE);
        assert!(label(&home_frame(&mut ui, &snap), hint).is_some());
        ui.push_event(egui::Event::Paste(link.clone()));
        let frame = edit_frame(&mut ui);
        assert_masked(&frame, 64);
        click(&mut ui, &frame, submit);
        let joined = home_frame(&mut ui, &snap);
        assert_masked(&joined, 64);
        assert_eq!(
            joined.commands,
            [CouchCommand::JoinRoom { code: link.clone() }]
        );
    }
}

#[test]
fn consumer_home_and_stats_keep_diagnostic_labels_out_of_view() {
    let mut ui = CouchUi::new();
    for (chip, expected) in [
        ("EEPROM 16K", "Save Ready"),
        ("EEPROM 4K", "Save Ready"),
        ("FlashRAM", "Save Ready"),
        ("SRAM", "Save Ready"),
        ("Eeprom4k", "Save Ready"),
        ("Eeprom16k", "Save Ready"),
        ("SramBanked", "Save Ready"),
        ("FlashRam", "Save Ready"),
        ("None", "No Save"),
        ("none", "No Save"),
    ] {
        let detail = format!("USA / {chip} / Recently played");
        let games = GAMES.map(|game| CouchGame {
            detail: Some(&detail),
            disambiguator: None,
            native: NativeStatus::Ready,
            launch_route: LaunchRoute::CachedNative,
            ..game
        });
        let frame = home_frame(
            &mut ui,
            &CouchHomeSnapshot {
                games: &games,
                ..home()
            },
        );
        let texts = painted_text(&frame);
        assert!(texts.contains(&"Ready"));
        assert!(texts.iter().filter(|&&t| t == "Native Ready").count() == 0);
        assert!(texts.iter().all(|&t| !t.contains("Instant Play")));
        ui.set_quick_drawer_open(true);
        ui.drawer.quick_opened_at = None;
        let stats = game_frame(
            &mut ui,
            &GameSnapshot {
                engine: EngineMode::LocalNativeAot,
                save_chip: Some(chip),
                fps: Some(60.0),
                live_stats: Some(LiveStats {
                    present_fps: Some(60.0),
                    negotiated_present_mode: Some("Mailbox"),
                    max_frame_latency: Some(2),
                    graphics_backend: Some("Metal"),
                    ..Default::default()
                }),
                ..game()
            },
        );
        let stats_texts = painted_text(&stats);
        assert!(stats_texts.contains(&"Native"), "{chip}: {stats_texts:?}");
        let _ = expected;
        for text in texts.iter().chain(&stats_texts) {
            for jargon in [
                chip,
                "Launch: Cached Native",
                "Static AOT",
                "Use Instant Play",
                "Mailbox",
                "VI/s",
            ] {
                assert!(!text.contains(jargon), "unexpected {jargon} in {text}");
            }
        }
    }
}

#[test]
fn consumer_home_tooltips_explain_actions_without_developer_options() {
    let games = [CouchGame {
        launch_route: LaunchRoute::BuildAndWait,
        ..GAMES[0]
    }];
    let snap = CouchHomeSnapshot {
        games: &games,
        ..home()
    };
    for (button, description) in [("Mod Profile...", "Preview your mods")] {
        let mut ui = CouchUi::new();
        ui.context().all_styles_mut(|style| {
            style.interaction.tooltip_delay = 0.0;
            style.interaction.show_tooltips_only_when_still = false;
        });
        let frame = open_home_menu(&mut ui, &snap, "Options");
        ui.push_event(egui::Event::PointerMoved(label(&frame, button).unwrap()));
        let hovered = home_frame(&mut ui, &snap);
        let texts = painted_text(&hovered);
        assert!(
            texts.iter().any(|text| text.contains(description)),
            "{button}"
        );
        assert!(texts.iter().all(
            |text| !text.contains("--no-build-first") && !text.contains("fn64.mod-profile.v1")
        ));
    }
}

#[test]
fn reopening_the_join_dialog_rechecks_the_invite_once() {
    let mut ui = multiplayer_tab();
    ui.set_join_code("ABC234");
    let opened = CouchHomeSnapshot {
        join_modal_open: true,
        ..home()
    };
    assert!(home_frame(&mut ui, &opened).commands.is_empty());
    home_frame(&mut ui, &home());
    assert_eq!(
        home_frame(&mut ui, &opened).commands,
        [CouchCommand::RunInvitePreflight { code: "ABC234".to_owned() }]
    );
    assert!(home_frame(&mut ui, &opened).commands.is_empty());
}

#[test]
fn joining_takes_a_code_or_a_whole_room_link() {
    let mut ui = multiplayer_tab();
    let frame = home_frame(&mut ui, &home());
    click(&mut ui, &frame, "Enter code or paste invite link...");
    home_frame(&mut ui, &home());
    let link = format!(
        "fn64://room/ABC234?key={}&relay=wss://relay.example.com",
        "a".repeat(32)
    );
    ui.push_event(egui::Event::Paste(link.clone()));
    let frame = home_frame(&mut ui, &home());
    let masked = format!(
        "fn64://room/ABC234?key={}&relay=wss://relay.example.com",
        "•".repeat(32)
    );
    assert!(painted_text(&frame).contains(&masked.as_str()));
    ui.push_key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(
        home_frame(&mut ui, &home()).commands,
        [CouchCommand::JoinRoom { code: link }]
    );
}

#[test]
fn live_stats_render_in_side_panel_only_across_all_tabs_with_scale_and_engine() {
    let mut ui = CouchUi::new();
    let active_snapshot = GameSnapshot {
        engine: EngineMode::LocalNativeAot,
        save_chip: Some("EEPROM 4K"),
        fps: Some(60.0),
        live_stats: Some(LiveStats {
            present_fps: Some(60.0),
            vi_fps: Some(59.9),
            frame_time_ms: Some(16.7),
            requested_scale: 4,
            actual_scale: 4,
            predicted_raster: Some((1280, 960)),
            graphics_backend: Some("Metal"),
            ..Default::default()
        }),
        ..game()
    };

    // Visible strictly inside the 320px right-edge Display sub-panel (plus vignette).
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let frame = game_frame(&mut ui, &active_snapshot);
    for clipped in &frame.full_output.shapes {
        let painted = clipped
            .shape
            .visual_bounding_rect()
            .intersect(clipped.clip_rect);
        assert!(
            !painted.is_positive() || painted.left() >= 960.0 - 65.0,
            "shape at {painted:?} overlaps the left game viewport"
        );
    }
    for expected in ["1280x960", "60.0 FPS", "Metal"] {
        assert!(
            label(&frame, expected).is_some(),
            "missing live readout {expected:?}"
        );
    }

    // Collapsing the Command Rail removes all live stats (never overlaid on game).
    ui.set_quick_drawer_open(false);
    let collapsed = game_frame(&mut ui, &active_snapshot);
    assert!(label(&collapsed, "1280x960").is_none());
    assert!(label(&collapsed, "60.0 FPS").is_none());
    assert!(label(&collapsed, "Metal").is_none());
}

#[test]
fn drawer_surfaces_auto_scale_hd_coverage_and_latency_presets_honestly() {
    use crate::couch::{
        HdCoverageStats, InternalResolution, LatencyPresetChoice, LatencyState, PresentModeOption,
        VisualsState,
    };
    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    let supported = [PresentModeOption::Fifo, PresentModeOption::Mailbox];
    let snapshot = GameSnapshot {
        visuals: VisualsState {
            resolution: InternalResolution::Auto,
            resolved_scale: Some(2),
            predicted_raster: Some((2048, 1040)),
            raster_budget_capped: true,
            ..Default::default()
        },
        latency: Some(LatencyState {
            preset: LatencyPresetChoice::Low,
            audio_target_ms: 40,
            audio_available: true,
            audio_underrun_delta: Some(2),
            negotiated_present_mode: "Mailbox",
            max_frame_latency: 1,
            selected_present_mode: PresentModeOption::Auto,
            supported_present_modes: &supported,
        }),
        live_stats: Some(LiveStats {
            present_fps: Some(60.0),
            vi_fps: Some(60.0),
            frame_time_ms: Some(16.7),
            requested_scale: 2,
            actual_scale: 2,
            auto_scale: true,
            predicted_raster: Some((2048, 1040)),
            raster_budget_capped: true,
            hd_coverage: Some(HdCoverageStats {
                total_fields: 120,
                enhanced_fields: 110,
                refused_fields: 4,
                suppressed_fields: 6,
            }),
            negotiated_present_mode: Some("Mailbox"),
            max_frame_latency: Some(1),
            latency_preset_label: Some("Low"),
            audio_underrun_delta: Some(2),
            graphics_backend: Some("Metal"),
            ..Default::default()
        }),
        ..game()
    };

    // Audio sub-panel exposes latency presets honestly.
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let root = game_frame(&mut ui, &snapshot);
    click(&mut ui, &root, "Audio");
    let audio_frame = game_frame(&mut ui, &snapshot);
    assert!(label(&audio_frame, "Queue target: 40 ms / Underruns +2").is_some());
    click(&mut ui, &audio_frame, "Safe (80 ms)");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::SetLatencyPreset(LatencyPresetChoice::Safe)]
    );

    // Display sub-panel shows live 2048x1040 readout + advanced HD coverage & present mode.
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let display_frame = game_frame_at(&mut ui, &snapshot, (1600, 2400));
    assert!(label(&display_frame, "2048x1040").is_some());
    assert!(label(&display_frame, "Immediate").is_none());
    assert!(label(&display_frame, "FIFO Relaxed").is_none());
    assert!(label(&display_frame, "VRR").is_none());
    click(&mut ui, &display_frame, "More Display, Textures & Engine");
    let expanded = game_frame_at(&mut ui, &snapshot, (1600, 2400));
    assert!(label(&expanded, "92% HD").is_some());
}

#[test]
fn shelf_hero_hides_play_dynamic_from_options_and_keeps_it_in_per_game_settings() {
    use crate::couch::{GameSettingsModalState, SaveChipChoice};

    let mut ui = CouchUi::new();

    // Cold build waiting route does NOT expose a primary Play Now / Instant Play button in Options.
    let cold_games = [CouchGame {
        launch_route: LaunchRoute::BuildAndWait,
        ..GAMES[0]
    }];
    let cold_snap = CouchHomeSnapshot {
        games: &cold_games,
        automatic_native: Some(true),
        ..home()
    };
    let frame = open_home_menu(&mut ui, &cold_snap, "Options");
    assert!(label(&frame, "Play Now").is_none());
    assert!(label(&frame, "Instant Play").is_none());

    // Cached native route shows Ready in the Launch Dock with no Play Now shortcut.
    let cached_games = [CouchGame {
        native: NativeStatus::Ready,
        launch_route: LaunchRoute::CachedNative,
        ..GAMES[0]
    }];
    let cached_snap = CouchHomeSnapshot {
        games: &cached_games,
        automatic_native: Some(true),
        ..home()
    };
    let frame = open_home_menu(&mut ui, &cached_snap, "Options");
    assert!(label(&frame, "Ready").is_some());
    assert!(label(&frame, "Native Ready").is_none());
    assert!(label(&frame, "Play Now").is_none());

    // Failed build surfaces the failure reason honestly and offers Compatibility Fallback
    // strictly inside Per-Game Settings -> Advanced / Compatibility Fallback.
    let failed_snap = CouchHomeSnapshot {
        game_settings: Some(GameSettingsModalState {
            game_id: "a",
            title: "Alpha Racer",
            raw_title: Some("ALPHA_RACER"),
            custom_title: None,
            genre: Some("Racing"),
            custom_genre: None,
            rom_sha256: Some("01"),
            save_chip: SaveChipChoice::Auto,
            detected_save_chip: None,
            save_file_summary: "No save files yet",
            in_room: false,
            cheats: None,
            notice: None,
            native: NativeStatus::Failed {
                reason: "compiler error",
            },
            engine_unavailable_note: None,
        }),
        automatic_native: Some(true),
        ..home()
    };
    let mut gs_ui = CouchUi::new();
    let collapsed = home_frame_at(&mut gs_ui, &failed_snap, (1280, 1200));
    click(&mut gs_ui, &collapsed, "Advanced / Compatibility Fallback");
    let expanded = home_frame_at(&mut gs_ui, &failed_snap, (1280, 1200));
    assert!(label(&expanded, "Native build failed: compiler error").is_some());
    click(&mut gs_ui, &expanded, "Launch Compatibility Fallback Once");
    assert_eq!(
        home_frame_at(&mut gs_ui, &failed_snap, (1280, 1200)).commands,
        [CouchCommand::PlayDynamic { id: "a".into() }]
    );

    // Display advanced engine panel never promises live migration while compiling in background.
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let compiling_game = GameSnapshot {
        engine: EngineMode::InstantPlay,
        native: NativeStatus::Compiling,
        ..game()
    };
    let base = game_frame_at(&mut ui, &compiling_game, (1600, 2400));
    click(&mut ui, &base, "More Display, Textures & Engine");
    let frame = game_frame_at(&mut ui, &compiling_game, (1600, 2400));
    assert!(
        label(
            &frame,
            "Native builds apply after a restart, not mid-session."
        )
        .is_some()
    );
}

#[test]
fn shelf_filter_recent_toggle_duplicates_disconnected_paths_and_stable_identity() {
    let shelf = [
        CouchGame {
            id: "/roms/us/alpha.z64",
            title: "Alpha Racer",
            raw_title: None,
            genre: Some("Racing"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Recently played / us/alpha.z64"),
            disambiguator: Some("us/alpha.z64"),
            content_hash: "01",
            native: NativeStatus::Ready,
            native_elapsed: None,
            recent: true,
            available: true,
            launch_route: LaunchRoute::CachedNative,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "/roms/eu/alpha.z64",
            title: "Alpha Racer",
            raw_title: None,
            genre: Some("Racing"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Found on this Mac / eu/alpha.z64"),
            disambiguator: Some("eu/alpha.z64"),
            content_hash: "02",
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            recent: false,
            available: true,
            launch_route: LaunchRoute::BuildAndWait,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "/Volumes/External/gamma.z64",
            title: "Gamma Drift",
            raw_title: None,
            genre: Some("Action"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Recently played / Path unavailable"),
            disambiguator: None,
            content_hash: "03",
            native: NativeStatus::Unavailable,
            native_elapsed: None,
            recent: true,
            available: false,
            launch_route: LaunchRoute::Unknown,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
    ];
    let snap = CouchHomeSnapshot {
        games: &shelf,
        ..home()
    };
    let mut ui = CouchUi::new();
    let frame = home_frame(&mut ui, &snap);

    // Focused game's disambiguator appears in the bottom launch dock (not cluttered on unfocused cards).
    assert!(label(&frame, "us/alpha.z64").is_some());
    assert!(label(&frame, "eu/alpha.z64").is_none());

    // Select the second duplicate by its unique path id.
    assert!(ui.select_game("/roms/eu/alpha.z64"));
    let eu_frame = home_frame(&mut ui, &snap);
    assert_eq!(ui.selected_game_id(), Some("/roms/eu/alpha.z64"));
    assert!(label(&eu_frame, "eu/alpha.z64").is_some());

    // Filtering by text matching the disambiguator keeps selection glued to that exact copy.
    ui.set_search_query("eu");
    let filtered = home_frame(&mut ui, &snap);
    assert_eq!(ui.search_query(), "eu");
    assert_eq!(ui.selected_game_id(), Some("/roms/eu/alpha.z64"));
    assert!(label(&filtered, "Gamma Drift").is_none());

    // Empty filter match shows clear recovery without forgetting the remembered id.
    ui.set_search_query("nonexistent");
    let empty = home_frame(&mut ui, &snap);
    assert!(label(&empty, "No matching games.").is_some());
    assert_eq!(ui.selected_game_id(), None);
    click(&mut ui, &empty, "Show All");
    home_frame(&mut ui, &snap);
    assert_eq!(ui.search_query(), "");
    assert_eq!(
        ui.selected_game_id(),
        Some("/roms/eu/alpha.z64"),
        "clearing the filter restores selection to the exact same game identity"
    );

    // Programmatic recent-only filter hides non-recent duplicate.
    ui.set_recent_only(true);
    let recent_frame = home_frame(&mut ui, &snap);
    assert!(ui.recent_only());
    assert!(label(&recent_frame, "eu/alpha.z64").is_none());
    assert!(label(&recent_frame, "Gamma Drift").is_some());

    // Disconnected path shows Locate ROM... and cannot be launched via Play or gamepad Activate.
    assert!(ui.select_game("/Volumes/External/gamma.z64"));
    let disconnected_frame = home_frame(&mut ui, &snap);
    assert!(label(&disconnected_frame, "Game file not found").is_some());
    assert!(label(&disconnected_frame, "Locate ROM...").is_some());
    assert!(home_frame(&mut ui, &snap).commands.is_empty());
    ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    assert!(home_frame(&mut ui, &snap).commands.is_empty());
}

#[test]
fn controller_only_navigation_cycles_filters_navigates_filtered_shelf_and_clears_on_back() {
    let mut ui = CouchUi::new();
    let snap = home();
    home_frame(&mut ui, &snap);

    // Navigate from shelf row 0 Up into Filter Row and step Right to Racing:
    // All -> Favorites -> Adventure -> Racing (zero shelf ejection!).
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
    home_frame(&mut ui, &snap);
    assert_eq!(
        ui.focus_graph().active_zone(),
        Some(crate::couch::focus::FocusZoneId::HOME_FILTER_ROW)
    );
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right)); // Favorites
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right)); // Adventure
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right)); // Racing
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    home_frame(&mut ui, &snap);
    // Return Down to the filtered shelf.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
    home_frame(&mut ui, &snap);
    // Only GAMES[0] ("a") has genre Racing.
    assert_eq!(ui.selected_game_id(), Some("a"));

    // Left/Right stays within the filtered genre shelf.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
    home_frame(&mut ui, &snap);
    assert_eq!(ui.selected_game_id(), Some("a"));

    // Activate on shelf plays the visible filtered game directly.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::Play { id: "a".into() }]
    );

    // Back clears the active filter (returning true), then a second Back returns false.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    assert!(!ui.home.has_active_filter());
    home_frame(&mut ui, &snap);
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::Back));
}

#[test]
fn couch_tab_save_summary_uses_actual_bindings_without_hardcoded_f5_f9() {
    let mut ui = CouchUi::new();
    let custom_bindings = SaveStateBindings {
        save_key: Some("F7"),
        load_key: Some("F8"),
        note: None,
    };
    let snap = GameSnapshot {
        save_states: Some(SaveStates {
            availability: SaveStatesAvailability::Available,
            active: StateSlot::Two,
            bindings: custom_bindings,
            cards: [
                SlotCardState::Empty,
                SlotCardState::Filled {
                    thumbnail: None,
                    relative_time: "2 min ago",
                    absolute_time: "2026-12-27 12:00:00 UTC",
                    play_time: Some("03m 10s"),
                    loadable: true,
                },
                SlotCardState::Empty,
                SlotCardState::Empty,
            ],
            ..SaveStates::default()
        }),
        ..game()
    };
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let frame = game_frame(&mut ui, &snap);
    assert!(label(&frame, "Save States").is_some());
    assert!(label(&frame, "Slot 2").is_some());
    assert!(label(&frame, "2 min ago").is_some());
    assert!(label(&frame, "F7 Save").is_some());
    assert!(label(&frame, "F8 Load").is_some());
    assert!(label(&frame, "F5 Save").is_none());
    assert!(label(&frame, "F9 Load").is_none());

    // Clicking "Save States" drills into the Save States sub-panel.
    click(&mut ui, &frame, "Save States");
    let saves = game_frame(&mut ui, &snap);
    assert!(label(&saves, "F7 / F8").is_some());
}

#[test]
fn filtered_selection_stays_stable_across_reorders_and_drives_multiplayer_host() {
    let games = [
        CouchGame {
            id: "a",
            title: "Alpha Racer",
            raw_title: None,
            genre: None,
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Recently played"),
            disambiguator: None,
            content_hash: "01",
            native: NativeStatus::Ready,
            native_elapsed: None,
            recent: true,
            available: true,
            launch_route: LaunchRoute::CachedNative,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "b",
            title: "Beta Quest",
            raw_title: None,
            genre: None,
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Added by you"),
            disambiguator: None,
            content_hash: "02",
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            recent: false,
            available: true,
            launch_route: LaunchRoute::BuildAndWait,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "c",
            title: "Gamma Quest",
            raw_title: None,
            genre: None,
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Added by you"),
            disambiguator: None,
            content_hash: "03",
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            recent: false,
            available: true,
            launch_route: LaunchRoute::BuildAndWait,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
    ];
    let snap = CouchHomeSnapshot {
        games: &games,
        ..home()
    };

    let mut ui = CouchUi::new();
    home_frame(&mut ui, &snap);
    assert!(ui.select_game("a"));
    home_frame(&mut ui, &snap);
    assert_eq!(ui.selected_game_id(), Some("a"));

    // Filter out A, leaving [B, C]. Visible active selection becomes B.
    ui.set_search_query("quest");
    home_frame(&mut ui, &snap);
    assert_eq!(ui.selected_game_id(), Some("b"));

    // Host reorders the shelf so C precedes B; active fallback must stay pinned to B.
    let reordered = [games[0], games[2], games[1]];
    let reordered_snap = CouchHomeSnapshot {
        games: &reordered,
        ..home()
    };
    home_frame(&mut ui, &reordered_snap);
    assert_eq!(
        ui.selected_game_id(),
        Some("b"),
        "visible fallback selection must follow game identity across reorders"
    );

    // Switching to Multiplayer and opening Create Room must host the visible active game B, never the hidden A.
    ui.select_home_tab(HomeTab::Multiplayer);
    let mp_frame = home_frame(&mut ui, &reordered_snap);
    click(&mut ui, &mp_frame, "+  Create Room");
    let create_frame = home_frame(&mut ui, &reordered_snap);
    assert!(label(&create_frame, "Beta Quest").is_some());
    assert!(label(&create_frame, "Alpha Racer").is_none());
    click(&mut ui, &create_frame, "Host Room");
    assert_eq!(
        home_frame(&mut ui, &reordered_snap).commands,
        [CouchCommand::HostOnline {
            id: "b".into(),
            private: false,
        }]
    );

    // Clearing the filter back in Library still restores the preferred game A.
    ui.select_home_tab(HomeTab::Library);
    ui.set_search_query("");
    home_frame(&mut ui, &reordered_snap);
    assert_eq!(ui.selected_game_id(), Some("a"));
}

#[test]
fn f5_f8_f9_home_ui_build_center_library_favorites_covers_repair_and_preflight() {
    use crate::couch::{
        BuildCenterUi, BuildQueueRow, BuildTrialUi, InvitePreflightUi, PreflightCheckRow,
        PreflightCheckStatus, ThumbnailImage,
    };

    let custom_rgba = [0x99u8; 4 * 4 * 4];
    let games = [
        CouchGame {
            id: "a",
            title: "Alpha Racer",
            raw_title: None,
            genre: Some("Racing"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Recently played / 2 copies"),
            disambiguator: None,
            content_hash: "01",
            native: NativeStatus::Failed {
                reason: "compiler error",
            },
            native_elapsed: None,
            recent: true,
            available: true,
            launch_route: LaunchRoute::Dynamic {
                reason: "Play-now active",
                background_note: Some("Native readiness applies after a restart."),
            },
            favorite: true,
            duplicate_count: 1,
            custom_cover: Some(ThumbnailImage {
                id: 42,
                width: 4,
                height: 4,
                rgba: &custom_rgba,
            }),
            has_custom_cover: true,
        },
        CouchGame {
            id: "b",
            title: "Missing Drift",
            raw_title: None,
            genre: Some("Action"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Added by you / Path unavailable"),
            disambiguator: None,
            content_hash: "02",
            native: NativeStatus::Unavailable,
            native_elapsed: None,
            recent: false,
            available: false,
            launch_route: LaunchRoute::Unknown,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
    ];
    let rows = [BuildQueueRow {
        id: "a",
        title: "Alpha Racer",
        status: NativeStatus::Failed {
            reason: "compiler error",
        },
        work_label: "Build",
        pace_label: Some("Queued"),
        trial: BuildTrialUi::Refused {
            reason: "crashed at field 40",
            attempts: 2,
        },
        failure_reason: Some("compiler error"),
        time_to_input_label: "Immediate (Dynamic)",
        native_readiness_label: "Failed",
        cache_bytes: 2 * 1024 * 1024,
        can_retry: true,
        can_stop: false,
    }];
    let center = BuildCenterUi {
        automatic: Some(true),
        play_while_building: Some(false),
        engine_ready: true,
        engine_requirement: "Local native engine ready (rev-1 / >= 5 GB free required).",
        play_state_label: "Idle — full speed builds permitted",
        cache_total_bytes: 2 * 1024 * 1024,
        cache_entry_count: 1,
        active_count: 1,
        rows: &rows,
        native_setup: None,
    };
    let snap = CouchHomeSnapshot {
        games: &games,
        automatic_native: Some(true),
        play_while_building: Some(false),
        build_center: Some(center),
        library_indexing: true,
        ..home()
    };

    let mut ui = CouchUi::new();
    let frame = home_frame(&mut ui, &snap);
    assert!(label(&frame, "2 copies").is_some());
    let frame = advanced_menu(&mut ui, &snap);

    // Settings main section hides "Play while building" and "Instant Play" copy.
    assert!(label(&frame, "Play while building").is_none());
    assert!(label(&frame, "Instant Play").is_none());

    // Native Build Center renders cleanly inside Settings tab with Retry button.
    let bc_frame = home_frame(&mut ui, &snap);
    assert!(label(&bc_frame, "Native Build Center").is_some());
    assert!(label(&bc_frame, "Failure: compiler error").is_some());
    click(&mut ui, &bc_frame, "Retry");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::RetryNativeBuild { id: "a".into() }]
    );

    // Toggle Favorite and Reset Cover on focused game via dock Options popover.
    let frame = open_home_menu(&mut ui, &snap, "Options");
    click(&mut ui, &frame, "Remove from Favorites");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::ToggleFavorite { id: "a".into() }]
    );
    let frame = open_home_menu(&mut ui, &snap, "Options");
    click(&mut ui, &frame, "Reset Cover");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::ClearCustomCover { id: "a".into() }]
    );

    // Select unavailable game and verify missing-file Locate ROM... action in the dock.
    ui.select_home_tab(HomeTab::Library);
    assert!(ui.select_game("b"));
    let missing_frame = home_frame(&mut ui, &snap);
    click(&mut ui, &missing_frame, "Locate ROM...");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::RepairMissingRom { id: "b".into() }]
    );

    // F9 Invite Preflight card: failed check disables Join Room Now and surfaces Remedy;
    // passing preflight enables Join Room Now -> ConfirmJoinAfterPreflight.
    ui.select_home_tab(HomeTab::Multiplayer);
    ui.set_join_code("ABC234");
    let failed_checks = [PreflightCheckRow {
        kind: crate::couch::PreflightCheckKind::RelayLatency,
        status: PreflightCheckStatus::Fail,
        summary: "Relay outage at 127.0.0.1:8787",
        remedy: Some("Check your connection."),
    }];
    let fail_snap = CouchHomeSnapshot {
        join_modal_open: true,
        invite_preflight: Some(InvitePreflightUi {
            invite_code: "ABC234",
            relay_url: "ws://127.0.0.1:8787",
            busy: false,
            ready_to_join: false,
            host_save_disclosure: "Host save policy: your own saves are never read or modified.",
            checks: &failed_checks,
        }),
        ..snap.clone()
    };
    let fail_frame = home_frame(&mut ui, &fail_snap);
    assert!(label(&fail_frame, "Connection").is_some());
    assert!(label(&fail_frame, "Check your connection.").is_some());
    click_last(&mut ui, &fail_frame, "Join Room");
    assert!(
        home_frame(&mut ui, &fail_snap).commands.is_empty(),
        "Join Room Now must stay disabled while any preflight check fails"
    );

    let pass_checks = [
        PreflightCheckRow {
            kind: crate::couch::PreflightCheckKind::BuildProtocol,
            status: PreflightCheckStatus::Pending,
            summary: "Verified on lobby connect",
            remedy: None,
        },
        PreflightCheckRow {
            kind: crate::couch::PreflightCheckKind::RelayLatency,
            status: PreflightCheckStatus::Pass,
            summary: "Relay reachable (24 ms)",
            remedy: None,
        },
    ];
    let pass_snap = CouchHomeSnapshot {
        join_modal_open: true,
        invite_preflight: Some(InvitePreflightUi {
            invite_code: "ABC234",
            relay_url: "ws://127.0.0.1:8787",
            busy: false,
            ready_to_join: true,
            host_save_disclosure: "Host save policy: your own saves are never read or modified.",
            checks: &pass_checks,
        }),
        ..snap
    };
    let pass_frame = home_frame(&mut ui, &pass_snap);
    assert!(label(&pass_frame, "Verified on lobby connect").is_some());
    click_last(&mut ui, &pass_frame, "Join Room");
    assert_eq!(
        home_frame(&mut ui, &pass_snap).commands,
        [CouchCommand::ConfirmJoinAfterPreflight {
            code: "ABC234".into(),
        }]
    );

    // Relay switcher toggles cleanly between production and local relays without restart.
    let mut relay_ui = CouchUi::new();
    relay_ui.select_home_tab(HomeTab::Multiplayer);
    relay_ui.set_relay_url("wss://relay.fn64.app");
    let relay_snap = CouchHomeSnapshot {
        relay_url: "wss://relay.fn64.app",
        ..home()
    };
    relay_ui
        .context()
        .global_style_mut(|s| s.animation_time = 0.);
    let closed = home_frame(&mut relay_ui, &relay_snap);
    click(&mut relay_ui, &closed, "+  Create Room");
    let create = home_frame(&mut relay_ui, &relay_snap);
    click(&mut relay_ui, &create, "Custom Relay (Advanced)");
    let f1 = home_frame(&mut relay_ui, &relay_snap);
    click(&mut relay_ui, &f1, "Local");
    let f2 = home_frame(&mut relay_ui, &relay_snap);
    assert_eq!(
        f2.commands,
        [CouchCommand::SetRelayUrl("ws://127.0.0.1:8787".into())]
    );
    click(&mut relay_ui, &f2, "Production");
    let f3 = home_frame(&mut relay_ui, &relay_snap);
    assert_eq!(
        f3.commands,
        [CouchCommand::SetRelayUrl("wss://relay.fn64.app".into())]
    );
}

#[test]
fn home_mod_profile_preview_renders_and_emits_approval_unmodified_and_dismiss() {
    use crate::couch::{ModProfilePackageUi, ModProfilePreviewUi};
    let mut ui = CouchUi::new();
    let packages = [ModProfilePackageUi {
        id: "core-pack",
        version: "1.0.0",
        summary: "1 patch, 1 setting, 1 rule file",
        permissions: "image.patch, memory.read, memory.write",
    }];
    let preview = ModProfilePreviewUi {
        profile_id: "synth-profile",
        source_summary: "source.z64 (0123456789abcdef)",
        derived_summary: "derived (fedcba9876543210)",
        receipt_prefix: "aaaaaaaaaaaaaaaa",
        sim_policy_prefix: "bbbbbbbbbbbbbbbb",
        effects_summary: "1 patch, 1 setting, 1 rule file",
        permissions_summary: "image.patch, memory.read, memory.write",
        conflicts_summary: None,
        save_location: "/tmp/mods/v1/b/r",
        packages: &packages,
        already_approved: false,
    };
    let snap = CouchHomeSnapshot {
        mod_profile_preview: Some(preview),
        ..home()
    };
    let frame = home_frame(&mut ui, &snap);
    assert!(label(&frame, "Mod Profile Preview - synth-profile").is_some());
    assert!(label(&frame, "Approve & Launch Mod Profile").is_some());
    assert!(label(&frame, "Launch Unmodified").is_some());

    click(&mut ui, &frame, "Approve & Launch Mod Profile");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::ApproveAndLaunchModProfile]
    );

    let frame = home_frame(&mut ui, &snap);
    click(&mut ui, &frame, "Launch Unmodified");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::LaunchUnmodifiedFromModPreview]
    );

    let frame = home_frame(&mut ui, &snap);
    click(&mut ui, &frame, "Cancel");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::DismissModProfilePreview]
    );
}

#[test]
fn quick_drawer_saves_a_clip_only_when_instant_replay_is_enabled() {
    let mut ui = CouchUi::new();
    ui.set_drawer_open(false);
    ui.set_quick_drawer_open(true);
    let mut snapshot = game();
    let action = "Save Last 15s Clip";
    assert!(label(&game_frame(&mut ui, &snapshot), action).is_none());
    snapshot.visuals.instant_replay = true;
    let frame = game_frame(&mut ui, &snapshot);
    click(&mut ui, &frame, action);
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::SaveInstantReplay]
    );
}

#[test]
fn quick_diagnostic_export_at_720p_preserves_footer_and_drawer() {
    use crate::model::DiagnosticStatus;
    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;
    let mut snapshot = GameSnapshot {
        diagnostics: DiagnosticStatus::Ready,
        ..game()
    };
    let base = game_frame_at(&mut ui, &snapshot, (1280, 2400));
    click(&mut ui, &base, "More Display, Textures & Engine");
    let layout = game_frame_at(&mut ui, &snapshot, (1280, 2400));
    assert!(label(&layout, "Export Diagnostic Zip").is_some());
    assert!(label(&layout, "Open Full Settings").is_some());
    click(&mut ui, &layout, "Export Diagnostic Zip");
    assert_eq!(
        game_frame_at(&mut ui, &snapshot, (1280, 2400)).commands,
        [CouchCommand::ExportDiagnosticZip]
    );
    assert!(ui.quick_drawer_open());
    snapshot.diagnostics = DiagnosticStatus::Writing;
    let writing = game_frame_at(&mut ui, &snapshot, (1280, 2400));
    assert!(label(&writing, "Saving\u{2026}").is_some());
    click(&mut ui, &writing, "Export Diagnostic Zip");
    assert!(game_frame_at(&mut ui, &snapshot, (1280, 2400))
        .commands
        .is_empty());
}

#[test]
fn quick_drawer_crop_toggle_works_in_match() {
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let snapshot = GameSnapshot {
        in_match: true,
        ..game()
    };
    let frame = game_frame(&mut ui, &snapshot);
    click(&mut ui, &frame, "Display");
    let display = game_frame(&mut ui, &snapshot);
    click(&mut ui, &display, "Widescreen HUD / Solo Crop");
    assert_eq!(
        game_frame(&mut ui, &snapshot).commands,
        [CouchCommand::ToggleSoloScreenCrop]
    );
}

#[test]
fn floating_f1_quick_drawer_works_and_coexists_cleanly_with_tab_docked_chat() {
    use crate::couch::{
        EnhancementsState, FeatureAvailability, GameAudio, InternalResolution,
        LatencyPresetChoice, LatencyState, PresentModeOption, UiScaleMode, VisualsState,
    };

    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let supported = [PresentModeOption::Fifo, PresentModeOption::Mailbox];
    let snap = GameSnapshot {
        game_title: Some("Alpenglow GP"),
        engine: EngineMode::LocalNativeAot,
        fps: Some(60.0),
        game_audio: Some(GameAudio {
            volume_percent: 80,
            muted: false,
        }),
        visuals: VisualsState {
            resolution: InternalResolution::Quadruple,
            aspect: crate::couch::GameAspect::Wide16x9,
            msaa: crate::MsaaMode::X4,
            ..Default::default()
        },
        enhancements: Some(EnhancementsState {
            widescreen: FeatureAvailability::Available,
            studio_monitor_crt_availability: FeatureAvailability::Available,
            solo_screen_crop_availability: FeatureAvailability::Available,
            ..Default::default()
        }),
        latency: Some(LatencyState {
            preset: LatencyPresetChoice::Low,
            audio_target_ms: 40,
            audio_available: true,
            audio_underrun_delta: Some(0),
            negotiated_present_mode: "Mailbox",
            max_frame_latency: 2,
            selected_present_mode: PresentModeOption::Auto,
            supported_present_modes: &supported,
        }),
        save_states: Some(SaveStates {
            availability: SaveStatesAvailability::Available,
            active: StateSlot::One,
            bindings: SaveStateBindings {
                save_key: Some("F5"),
                load_key: Some("F9"),
                note: None,
            },
            cards: [
                SlotCardState::Filled {
                    thumbnail: None,
                    relative_time: "2m ago",
                    absolute_time: "2026-12-28 12:00:00 UTC",
                    play_time: Some("01:14"),
                    loadable: true,
                },
                SlotCardState::Empty,
                SlotCardState::Empty,
                SlotCardState::Empty,
            ],
            ..SaveStates::default()
        }),
        ..game()
    };

    let frame = game_frame(&mut ui, &snap);
    for expected in [
        "Alpenglow GP",
        "Native",
        "60 FPS",
        "Resume",
        "Save States",
        "Display",
        "Audio",
        "80%",
        "Controls",
        "Cheats",
        "Online Room",
        "Quit to Library",
        "Esc Resume",
        "F5 Save",
        "F9 Load",
    ] {
        assert!(label(&frame, expected).is_some(), "missing {expected:?}");
    }

    // Drill into Display and apply Authentic preset.
    click(&mut ui, &frame, "Display");
    let display = game_frame(&mut ui, &snap);
    click(&mut ui, &display, "Authentic");
    assert_eq!(
        game_frame(&mut ui, &snap).commands,
        [CouchCommand::ApplyPreset(
            crate::couch::VisualPreset::Original
        )]
    );

    // Return to root and Quit to Library.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    let root = game_frame(&mut ui, &snap);
    click(&mut ui, &root, "Quit to Library");
    assert_eq!(
        game_frame(&mut ui, &snap).commands,
        [CouchCommand::ReturnToLibrary]
    );

    // Scale mode defaults to Couch (1.25x) and cycles across Compact/Couch/Tv keeping all 6 root rows visible.
    assert_eq!(ui.ui_scale_mode(), UiScaleMode::Couch);
    ui.set_ui_scale_mode(UiScaleMode::Tv);
    assert_eq!(ui.ui_scale_mode(), UiScaleMode::Tv);
    let scaled_frame = game_frame_at(&mut ui, &snap, (1280, 720));
    assert!(label(&scaled_frame, "Online Room").is_some());
}

#[test]
fn floating_f1_quick_drawer_gamepad_nav_focuses_resume_activates_controls_and_closes_on_b() {
    let mut ui = CouchUi::new();
    let snap = GameSnapshot {
        game_title: Some("Alpenglow GP"),
        save_states: Some(SaveStates {
            availability: SaveStatesAvailability::Available,
            active: StateSlot::One,
            cards: [
                SlotCardState::Filled {
                    thumbnail: None,
                    relative_time: "2m ago",
                    absolute_time: "2026-12-28 12:00:00 UTC",
                    play_time: Some("01:14"),
                    loadable: true,
                },
                SlotCardState::Empty,
                SlotCardState::Empty,
                SlotCardState::Empty,
            ],
            ..SaveStates::default()
        }),
        ..game()
    };

    // 1. Opening Command Rail focuses Resume by default; pressing Activate (A) closes/resumes.
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let opened = game_frame(&mut ui, &snap);
    let resume_pos = label(&opened, "Resume").expect("Resume visible");
    let focused_rect = ui
        .context()
        .memory(|m| m.focused())
        .and_then(|id| ui.context().read_response(id))
        .map(|resp| resp.rect);
    assert!(
        focused_rect.is_some_and(|rect| rect.contains(resume_pos)),
        "Resume must be focused by default on Command Rail open"
    );
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    game_frame(&mut ui, &snap);
    assert!(
        !ui.quick_drawer_open(),
        "pressing A on default-focused Resume must close the Command Rail"
    );

    // 2. Pressing Back (B) immediately closes the Command Rail even while Resume is focused.
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    game_frame(&mut ui, &snap);
    assert!(ui.quick_drawer_open());
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    assert!(
        !ui.quick_drawer_open(),
        "pressing B at Command Rail root must resume immediately"
    );

    // 3. Navigating to Controls and pressing A opens the sub-panel; B returns to Root,
    //    and a second B closes the Command Rail.
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let frame = game_frame(&mut ui, &snap);
    let ctrl_pos = label(&frame, "Controls").expect("Controls visible");
    let mut reached_ctrl = false;
    for _ in 0..12 {
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        game_frame(&mut ui, &snap);
        let focused_rect = ui
            .context()
            .memory(|m| m.focused())
            .and_then(|id| ui.context().read_response(id))
            .map(|resp| resp.rect);
        if focused_rect.is_some_and(|rect| rect.contains(ctrl_pos)) {
            reached_ctrl = true;
            break;
        }
    }
    assert!(reached_ctrl, "gamepad Down must move focus to Controls row");
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    let sub_frame = game_frame(&mut ui, &snap);
    assert!(
        ui.in_quick_subview(),
        "activating Controls must open sub-panel"
    );
    assert!(label(&sub_frame, "CONTROLLER PORT").is_some());
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    let root_frame = game_frame(&mut ui, &snap);
    assert!(ui.quick_drawer_open());
    assert!(
        label(&root_frame, "Resume").is_some(),
        "first B from sub-panel returns to Command Rail root"
    );
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    assert!(
        !ui.quick_drawer_open(),
        "second B at root closes the Command Rail"
    );
}

#[test]
fn visuals_tab_smooth_3d_motion_toggle_discloses_latency_and_truthful_inactive_reason() {
    use crate::couch::{EnhancementsState, FeatureAvailability, SmoothMotionState};
    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    ui.open_display_subview();
    ui.drawer.quick_opened_at = None;

    let enh = Some(EnhancementsState {
        smooth_motion_availability: FeatureAvailability::Available,
        ..Default::default()
    });
    let snap_off = GameSnapshot {
        enhancements: enh,
        smooth_motion: Some(SmoothMotionState {
            enabled: false,
            active: false,
            inactive_reason: None,
            guest_frames: 60,
            interpolated_subframes: 0,
            distinct_scene_hz: None,
        }),
        ..game()
    };
    let base = game_frame_at(&mut ui, &snap_off, (1600, 2400));
    click(&mut ui, &base, "More Display, Textures & Engine");
    let frame_off = game_frame_at(&mut ui, &snap_off, (1600, 2400));
    assert!(label(&frame_off, "120 Hz Smooth 3D Motion").is_some());
    assert!(
        frame_off.full_output.shapes.iter().any(|c| matches!(
            &c.shape,
            egui::Shape::Text(t) if t.galley.text().contains("17-50 ms") || t.galley.text().contains("17\u{2013}50 ms")
        )),
        "Display advanced panel must disclose the 17-50 ms visual latency"
    );

    let snap_inactive = GameSnapshot {
        enhancements: enh,
        smooth_motion: Some(SmoothMotionState {
            enabled: true,
            active: false,
            inactive_reason: Some("Requires 120 Hz target (currently Native)"),
            guest_frames: 60,
            interpolated_subframes: 0,
            distinct_scene_hz: None,
        }),
        ..game()
    };
    let frame_inactive = game_frame_at(&mut ui, &snap_inactive, (1600, 2400));
    assert!(
        frame_inactive.full_output.shapes.iter().any(|c| matches!(
            &c.shape,
            egui::Shape::Text(t) if t.galley.text().contains("Requires 120 Hz target")
        )),
        "enabled-but-inactive state must display the truthful inactive reason"
    );

    let snap_active = GameSnapshot {
        enhancements: enh,
        smooth_motion: Some(SmoothMotionState {
            enabled: true,
            active: true,
            inactive_reason: None,
            guest_frames: 30,
            interpolated_subframes: 90,
            distinct_scene_hz: Some(30),
        }),
        ..game()
    };
    let frame_active = game_frame_at(&mut ui, &snap_active, (1600, 2400));
    assert!(label(&frame_active, "Active").is_some());
}

#[test]
fn lobby_voice_bar_and_per_peer_controls_emit_typed_voice_commands() {
    use crate::couch::{VoiceModeChoice, VoicePeerUi, VoiceState};

    let mut ui = multiplayer_tab();
    const PEERS: [VoicePeerUi; 1] = [VoicePeerUi {
        member_id: 1,
        speaking: true,
        level_pct: 64,
        muted: false,
        volume_pct: 100,
    }];
    const DEVICES: [&str; 1] = ["USB Headset"];
    let voice = VoiceState {
        mode: VoiceModeChoice::PushToTalk,
        muted: false,
        deafened: false,
        ptt_active: false,
        local_speaking: false,
        local_level_pct: 0,
        input_device: None,
        input_devices: &DEVICES,
        status: None,
        peers: &PEERS,
    };
    let snap = lobby(RoomInfo {
        voice: Some(voice),
        ..hosted()
    });
    let frame = home_frame(&mut ui, &snap);
    assert!(label(&frame, "Open Mic").is_some());
    assert!(label(&frame, "100%").is_some());

    click(&mut ui, &frame, "Open Mic");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetVoiceMode(VoiceModeChoice::OpenMic)]
    );

    // Open Blake's Peer Options tray (`100%`) to adjust per-peer volume.
    let frame = home_frame(&mut ui, &snap);
    click(&mut ui, &frame, "100%");
    let tray = home_frame(&mut ui, &snap);
    click(&mut ui, &tray, "+");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetPeerVoiceVolumePercent {
            member: 1,
            volume_pct: 125,
        }]
    );

    // Holding Push-to-Talk in the lobby emits press and release cleanly.
    let frame = home_frame(&mut ui, &snap);
    let pos = label(&frame, "Push-to-Talk").unwrap();
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(button(pos, true));
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetPushToTalk(true)]
    );
    ui.push_event(button(pos, false));
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetPushToTalk(false)]
    );

    let ptt_id = ui
        .focus_graph()
        .zones()
        .iter()
        .find_map(|zone| {
            zone.enabled_controls()
                .find(|control| {
                    zone.control_rect(control.id)
                        .is_some_and(|rect| rect.contains(pos))
                })
                .map(|control| control.id)
        })
        .expect("focusable push-to-talk");
    ui.context().memory_mut(|m| m.request_focus(ptt_id));
    assert!(ui.sync_gamepad_ptt(true));
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetPushToTalk(true)]
    );
    assert!(home_frame(&mut ui, &snap).commands.is_empty());
    assert!(ui.sync_gamepad_ptt(false));
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetPushToTalk(false)]
    );
    ui.context().memory_mut(|m| m.request_focus(ptt_id));
    ui.sync_gamepad_ptt(true);
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetPushToTalk(true)]
    );
    ui.release_focus();
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetPushToTalk(false)]
    );
    ui.sync_gamepad_ptt(false);

    // Opening the lobby microphone selector triggers a single explicit refresh.
    let frame = home_frame(&mut ui, &snap);
    click(&mut ui, &frame, "Default mic");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::RefreshVoiceInputDevices]
    );
    // Subsequent frames while the dropdown stays open must not spam refreshes.
    assert!(home_frame(&mut ui, &snap).commands.is_empty());
}

#[test]
fn drawer_voice_controls_support_open_mic_and_remote_peer_mute() {
    use crate::couch::{VoiceModeChoice, VoicePeerUi, VoiceState};

    let mut ui = CouchUi::new();
    let members = [
        RoomMember {
            id: 0,
            name: "You",
            seat: Some(1),
            game: MemberGame::Ready,
            ping_ms: None,
            me: true,
            host: true,
            chat_muted: false,
            ready: false,
            region: None,
        },
        RoomMember {
            id: 1,
            name: "Blake",
            seat: Some(2),
            game: MemberGame::Ready,
            ping_ms: Some(32),
            me: false,
            host: false,
            chat_muted: false,
            ready: false,
            region: None,
        },
    ];
    let peers = [VoicePeerUi {
        member_id: 1,
        speaking: true,
        level_pct: 80,
        muted: false,
        volume_pct: 100,
    }];
    let voice = VoiceState {
        mode: VoiceModeChoice::PushToTalk,
        muted: false,
        deafened: false,
        ptt_active: false,
        local_speaking: false,
        local_level_pct: 0,
        input_device: None,
        input_devices: &[],
        status: Some("No microphone detected."),
        peers: &peers,
    };
    let snap = GameSnapshot {
        ports: [
            CouchPort {
                occupant: PortOccupant::Local,
                name: "You",
                ready: true,
                speaking: false,
                ping_ms: None,
            },
            CouchPort {
                occupant: PortOccupant::Remote,
                name: "Blake",
                ready: true,
                speaking: true,
                ping_ms: Some(32),
            },
            CouchPort::default(),
            CouchPort::default(),
        ],
        room: Some(RoomInfo {
            code: "ROOM-1",
            members: &members,
            voice: Some(voice),
            ..RoomInfo::default()
        }),
        ..game()
    };
    ui.open_online_room_subview();
    ui.drawer.quick_opened_at = None;
    let frame = game_frame_at(&mut ui, &snap, (1600, 1400));
    assert!(label(&frame, "Open Mic").is_some());
    assert!(label(&frame, "No microphone detected.").is_some());
    assert!(label(&frame, "100%").is_some());

    click(&mut ui, &frame, "Open Mic");
    assert_eq!(
        game_frame_at(&mut ui, &snap, (1600, 1400)).commands,
        [CouchCommand::SetVoiceMode(VoiceModeChoice::OpenMic)]
    );
}

#[test]
fn only_hosts_see_moderation_for_other_members_in_both_views() {
    for is_host in [true, false] {
        let room = RoomInfo {
            is_host,
            ..hosted()
        };
        let mut snapshot = game();
        snapshot.room = Some(room);
        snapshot.ports[2].occupant = PortOccupant::Remote;
        snapshot.ports[2].name = "Blake";
        let mut in_game_ui = CouchUi::new();
        in_game_ui.open_online_room_subview();
        in_game_ui.drawer.quick_opened_at = None;
        let mut lobby_ui = multiplayer_tab();
        let lobby_initial = home_frame(&mut lobby_ui, &lobby(room));
        // Expand Blake's Peer Options tray in staging.
        click(&mut lobby_ui, &lobby_initial, "100%");
        let lobby_expanded = home_frame(&mut lobby_ui, &lobby(room));
        let in_game = game_frame_at(&mut in_game_ui, &snapshot, (1600, 1400));
        // Staging opens one peer tray at a time (Blake = 1); in-game rail shows Blake + Casey (= 2).
        for (frame, expected_if_host) in [(&lobby_expanded, 1), (&in_game, 2)] {
            for label in ["Mute Room", "Kick", "Ban"] {
                let count = frame.full_output.shapes.iter().filter(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(t) if t.galley.text() == label)
                }).count();
                assert_eq!(
                    count,
                    if is_host { expected_if_host } else { 0 },
                    "{label}"
                );
            }
        }
    }
}

#[test]
fn room_moderation_and_local_voice_actions_target_the_right_peer() {
    use crate::couch::{VoiceModeChoice, VoiceState};

    for docked in [false, true] {
        for muted in [false, true] {
            let mut ui = multiplayer_tab();
            if docked {
                ui.open_online_room_subview();
                ui.drawer.quick_opened_at = None;
            }
            let members = [
                MEMBERS[0],
                RoomMember {
                    id: 17,
                    seat: Some(2),
                    chat_muted: muted,
                    ..MEMBERS[1]
                },
            ];
            let room = RoomInfo {
                members: &members,
                voice: Some(VoiceState {
                    mode: VoiceModeChoice::OpenMic,
                    ..Default::default()
                }),
                ..hosted()
            };
            let mut snapshot = game();
            snapshot.room = Some(room);
            snapshot.ports[1].occupant = PortOccupant::Remote;
            snapshot.ports[1].name = members[1].name;
            let render = |ui: &mut CouchUi| {
                if docked {
                    game_frame_at(ui, &snapshot, (1600, 1400))
                } else {
                    home_frame(
                        ui,
                        &CouchHomeSnapshot {
                            room: Some(room),
                            ..home()
                        },
                    )
                }
            };
            let mut frame = render(&mut ui);
            if !docked {
                // Expand Peer Options tray in staging.
                click(&mut ui, &frame, "100%");
                frame = render(&mut ui);
            }
            for (text, expected) in [
                (
                    "Muted",
                    vec![
                        CouchCommand::SetVoiceMode(VoiceModeChoice::Muted),
                        CouchCommand::SetMuted(true),
                    ],
                ),
                ("Deafen", vec![CouchCommand::SetDeafened(true)]),
                (
                    "Mute Peer",
                    vec![CouchCommand::SetPeerVoiceMuted {
                        member: 17,
                        muted: true,
                    }],
                ),
                (
                    if muted { "Unmute Room" } else { "Mute Room" },
                    vec![CouchCommand::SetPeerChatMuted {
                        member: 17,
                        muted: !muted,
                    }],
                ),
                ("Kick", vec![]),
                ("Confirm Kick", vec![CouchCommand::KickPeer { member: 17 }]),
                ("Ban", vec![]),
                ("Confirm Ban", vec![CouchCommand::BanPeer { member: 17 }]),
            ] {
                click(&mut ui, &frame, text);
                frame = render(&mut ui);
                assert_eq!(frame.commands, expected, "{text}, docked={docked}");
            }
        }
    }
}

#[test]
fn muted_guest_sees_host_notice_and_cannot_send_chat() {
    let members = [
        RoomMember {
            me: false,
            ..MEMBERS[0]
        },
        RoomMember {
            me: true,
            chat_muted: true,
            ..MEMBERS[1]
        },
    ];
    let room = RoomInfo {
        is_host: false,
        members: &members,
        ..hosted()
    };
    for docked in [false, true] {
        let mut ui = multiplayer_tab();
        if docked {
            ui.open_online_room_subview();
            ui.drawer.quick_opened_at = None;
        }
        let render = |ui: &mut CouchUi| {
            if docked {
                game_frame_at(
                    ui,
                    &GameSnapshot {
                        room: Some(room),
                        ..game()
                    },
                    (1600, 1400),
                )
            } else {
                home_frame(
                    ui,
                    &CouchHomeSnapshot {
                        room: Some(room),
                        ..home()
                    },
                )
            }
        };
        let frame = render(&mut ui);
        assert!(label(&frame, "Chat and voice muted by host").is_some());
        assert!(label(&frame, "Kick").is_none());
        click(&mut ui, &frame, "Message room...");
        render(&mut ui);
        assert!(!ui.wants_keyboard_input());
    }
}

#[test]
fn narrow_dock_aligns_tabs_and_peer_volume_columns_across_mute_states() {
    use crate::couch::{VoicePeerUi, VoiceState};

    let peers = [
        VoicePeerUi {
            member_id: 1,
            volume_pct: 75,
            ..Default::default()
        },
        VoicePeerUi {
            member_id: 2,
            muted: true,
            ..Default::default()
        },
    ];
    let members = [
        MEMBERS[0],
        MEMBERS[1],
        RoomMember {
            seat: Some(4),
            ..MEMBERS[2]
        },
    ];
    let mut snap = game();
    snap.room = Some(RoomInfo {
        members: &members,
        voice: Some(VoiceState {
            peers: &peers,
            ..Default::default()
        }),
        ..hosted()
    });
    for member in &members[1..] {
        let port = &mut snap.ports[usize::from(member.seat.unwrap() - 1)];
        port.occupant = PortOccupant::Remote;
        port.name = member.name;
    }
    let mut ui = CouchUi::new();
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    ui.open_online_room_subview();
    ui.drawer.quick_opened_at = None;
    let mut frame = ui.run_game((1000, 1200), 1.0, &snap);
    frame.full_output.textures_delta.clear();
    assert_eq!(ui.last_quick_rect.unwrap().left(), 680.0);
    assert_eq!(ui.last_quick_rect.unwrap().width(), 320.0);
    let centers = |label: &str| {
        frame
            .full_output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()).center())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    for button in ["-", "+"] {
        let column = centers(button);
        assert_eq!(column.len(), 2);
        assert!((column[0].x - column[1].x).abs() < 1.0, "{column:?}");
        for (pos, value) in column.iter().zip(["75%", "100%"]) {
            assert!((pos.y - centers(value)[0].y).abs() < 1.0, "{pos:?} {value}");
        }
    }
}

#[test]
fn player_screens_render_without_middot_separators() {
    use crate::couch::profile_picker::{Accent, ProfileAvatar, UserProfile};
    fn check(frame: CouchFrame, heading: &str) {
        assert!(label(&frame, heading).is_some(), "missing {heading}");
        fn check_shape(shape: &egui::Shape) {
            match shape {
                egui::Shape::Text(text) => {
                    let copy = text.galley.text();
                    assert!(!copy.contains('\u{b7}'), "unexpected separator in {copy:?}");
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(check_shape),
                _ => {}
            }
        }
        for clipped in &frame.full_output.shapes {
            check_shape(&clipped.shape);
        }
    }

    let players = [UserProfile {
        id: "default".into(),
        name: "Sky".into(),
        avatar: ProfileAvatar::default(),
        accent: Accent::Cobalt,
        created_at_epoch_s: 0,
    }];
    let snap = CouchHomeSnapshot {
        profiles: &players,
        active_player: Some("default"),
        ..home()
    };
    let mut ui = CouchUi::new();
    let frame = home_frame(&mut ui, &snap);
    click(&mut ui, &frame, "S");
    check(frame, "Play");
    home_frame(&mut ui, &snap);
    check(home_frame(&mut ui, &snap), "Your Profile");
    let welcome = CouchHomeSnapshot {
        ftue: Some(crate::couch::FtueState {
            visible: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    check(
        home_frame(&mut CouchUi::new(), &welcome),
        "Add Games Folder…",
    );
    let mut ui = CouchUi::new();
    ui.select_home_tab(HomeTab::Multiplayer);
    check(home_frame(&mut ui, &snap), "Create Room");
    ui.set_drawer_open(false);
    ui.set_quick_drawer_open(true);
    check(game_frame(&mut ui, &game()), "Resume");
}

#[test]
fn play_online_keeps_server_controls_and_build_tools_out_of_the_way() {
    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    ui.select_home_tab(HomeTab::Multiplayer);
    let snap = CouchHomeSnapshot {
        relay_url: "wss://relay.fn64.app",
        ..home()
    };
    let frame = home_frame(&mut ui, &snap);
    for clipped in &frame.full_output.shapes {
        if let egui::Shape::Text(text) = &clipped.shape {
            if matches!(text.galley.text(), "Join Room" | "Host Room" | "Open Rooms") {
                assert!(
                    clipped.clip_rect.contains_rect(text.visual_bounding_rect()),
                    "{} must fit within the card",
                    text.galley.text(),
                );
            }
        }
    }
    for text in ["All Rooms", "Matching ROMs", "Open Slots", "+  Create Room", "Refresh"] {
        assert!(label(&frame, text).is_some(), "missing {text}");
    }
    for text in [
        "Production",
        "Local",
        snap.relay_url,
        "Preflight Check",
        "Build Center",
    ] {
        assert!(label(&frame, text).is_none(), "unexpected {text}");
    }
    click(&mut ui, &frame, "+  Create Room");
    let create = home_frame(&mut ui, &snap);
    assert!(label(&create, "Host Room").is_some());
    click(&mut ui, &create, "Custom Relay (Advanced)");
    let expanded = home_frame(&mut ui, &snap);
    for text in ["Production", "Local"] {
        assert!(label(&expanded, text).is_some(), "missing {text}");
    }
}

#[test]
fn quick_drawer_game_volume_and_mute_are_independent_of_voice_chat() {
    use crate::couch::{GameAudio, GameAudioChange};
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let mut snap = GameSnapshot {
        game_audio: Some(GameAudio {
            volume_percent: 70,
            muted: false,
        }),
        muted: true,
        ..game()
    };
    let root = game_frame(&mut ui, &snap);
    assert!(label(&root, "70%").is_some());
    click(&mut ui, &root, "Audio");
    let frame = game_frame(&mut ui, &snap);
    assert!(label(&frame, "Game Volume").is_some());
    assert!(label(&frame, "70%").is_some());
    click(&mut ui, &frame, "Mute Game Audio");
    assert_eq!(
        game_frame(&mut ui, &snap).commands,
        [CouchCommand::GameAudio(GameAudioChange::Mute(true))]
    );
    snap.game_audio.as_mut().unwrap().muted = true;
    let muted = game_frame(&mut ui, &snap);
    click(&mut ui, &muted, "Mute Game Audio");
    assert_eq!(
        game_frame(&mut ui, &snap).commands,
        [CouchCommand::GameAudio(GameAudioChange::Mute(false))]
    );

    let id = ui.drawer.volume_slider.expect("volume slider");
    let slider = ui.context().read_response(id).unwrap();
    let pos = slider.rect.center();
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(button(pos, true));
    let mut drag = ui.run_game(WINDOW, 1., &snap);
    drag.full_output.textures_delta.clear();
    assert_eq!(
        drag.commands,
        [CouchCommand::GameAudio(GameAudioChange::Volume {
            percent: 50,
            commit: false
        })]
    );
    snap.game_audio.as_mut().unwrap().volume_percent = 50;
    ui.push_event(button(pos, false));
    assert_eq!(
        game_frame(&mut ui, &snap).commands,
        [CouchCommand::GameAudio(GameAudioChange::Volume {
            percent: 50,
            commit: true
        })]
    );

    // Focus slider via gamepad Down in Audio sub-panel and nudge Right.
    ui.open_command_rail_subview(crate::couch::drawer::QuickSubview::Audio);
    ui.drawer.quick_opened_at = None;
    game_frame(&mut ui, &snap);
    for _ in 0..10 {
        if ui.context().memory(|m| m.has_focus(id)) {
            break;
        }
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        game_frame(&mut ui, &snap);
    }
    assert!(ui.context().memory(|m| m.has_focus(id)));
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
    assert_eq!(
        game_frame(&mut ui, &snap).commands,
        [CouchCommand::GameAudio(GameAudioChange::Volume {
            percent: 51,
            commit: true
        })]
    );
    snap.game_audio = None;
    let inactive = game_frame(&mut ui, &snap);
    assert!(label(&inactive, "Game audio unavailable").is_some());
    assert!(ui.drawer.volume_slider.is_none());
}

#[test]
fn online_match_quit_requires_explicit_confirmation_while_offline_returns_immediately() {
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;

    let online = GameSnapshot {
        in_match: true,
        ..game()
    };
    let frame = game_frame(&mut ui, &online);
    click(&mut ui, &frame, "Leave Match");
    let confirm = game_frame(&mut ui, &online);
    assert!(
        confirm.commands.is_empty(),
        "clicking Leave Match during an active online match must ask for confirmation first"
    );
    assert!(label(&confirm, "Leave this online match and return to Library?").is_some());
    assert!(label(&confirm, "Stay").is_some());
    assert!(label(&confirm, "Leave Match").is_some());

    // Stay dismisses the confirmation without leaving.
    click(&mut ui, &confirm, "Stay");
    let stayed = game_frame(&mut ui, &online);
    assert!(stayed.commands.is_empty());
    assert!(label(&stayed, "Leave this online match and return to Library?").is_none());

    // Clicking Leave Match -> confirm Leave Match emits ReturnToLibrary.
    click(&mut ui, &stayed, "Leave Match");
    let confirm_again = game_frame(&mut ui, &online);
    click(&mut ui, &confirm_again, "Leave Match");
    assert_eq!(
        game_frame(&mut ui, &online).commands,
        [CouchCommand::ReturnToLibrary]
    );
}

#[test]
fn controller_studio_port_selector_and_ptt_controls_emit_commands() {
    use crate::couch::ControllerStudioState;

    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;

    let studio = ControllerStudioState {
        selected_port: 1,
        ptt_key_label: "V",
        ptt_gamepad_label: "Off",
        ..ControllerStudioState::default()
    };
    let snap = GameSnapshot {
        controller_studio: Some(studio),
        ..game()
    };

    let root = game_frame_at(&mut ui, &snap, (1600, 1400));
    click(&mut ui, &root, "Controls");
    let panel = game_frame_at(&mut ui, &snap, (1600, 1400));
    assert!(label(&panel, "Port 1").is_some());
    assert!(label(&panel, "Port 2").is_some());
    assert!(label(&panel, "PUSH-TO-TALK (VOICE)").is_some());

    click(&mut ui, &panel, "Port 2");
    assert_eq!(
        game_frame_at(&mut ui, &snap, (1600, 1400)).commands,
        [CouchCommand::SelectControllerPort(2)]
    );

    let panel = game_frame_at(&mut ui, &snap, (1600, 1400));
    click(&mut ui, &panel, "V");
    assert_eq!(
        game_frame_at(&mut ui, &snap, (1600, 1400)).commands,
        [CouchCommand::BeginPttRemap { gamepad: false }]
    );
}

#[test]
fn home_game_settings_panel_renders_save_chip_show_files_and_offline_cheats_only_offline() {
    use crate::couch::{
        CheatRuleItem, GameSettingsModalState, OfflineCheatsState, SaveChipChoice,
    };

    let mut ui = CouchUi::new();
    let rules = [CheatRuleItem {
        label: "Infinite Lives",
        enabled: true,
        line_count: 1,
    }];
    let cheats = OfflineCheatsState {
        entries: &rules,
        status: None,
        status_is_error: false,
        restart_required: false,
        cheats_path: None,
    };
    let modal = GameSettingsModalState {
        game_id: "sample-game",
        title: "Sample Game",
        raw_title: Some("SAMPLE_GAME_U"),
        custom_title: None,
        genre: Some("Racing"),
        custom_genre: None,
        rom_sha256: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        save_chip: SaveChipChoice::Auto,
        detected_save_chip: Some("EEPROM 4k"),
        save_file_summary: "No save file yet",
        in_room: false,
        cheats: Some(cheats),
        notice: None,
        native: NativeStatus::Ready,
        engine_unavailable_note: None,
    };
    let snap = CouchHomeSnapshot {
        game_settings: Some(modal),
        ..home()
    };

    let frame = home_frame_at(&mut ui, &snap, (1600, 1200));
    assert!(label(&frame, "Show Save Files").is_some());
    assert!(label(&frame, "OFFLINE CHEATS (GAMESHARK)").is_some());
    assert!(label(&frame, "Offline only").is_some());
    assert!(label(&frame, "Infinite Lives").is_some());

    click(&mut ui, &frame, "Show Save Files");
    assert_eq!(
        home_frame_at(&mut ui, &snap, (1600, 1200)).commands,
        [CouchCommand::ShowSaveFiles {
            id: Some("sample-game".to_owned()),
        }]
    );

    let frame = home_frame_at(&mut ui, &snap, (1600, 1200));
    click(&mut ui, &frame, "SRAM");
    assert_eq!(
        home_frame_at(&mut ui, &snap, (1600, 1200)).commands,
        [CouchCommand::SetGameSaveChip {
            id: Some("sample-game".to_owned()),
            chip: SaveChipChoice::Sram,
        }]
    );

    // Inside an online room, offline cheats must be hidden from the Cheats sub-panel.
    let mut drawer_ui = CouchUi::new();
    drawer_ui.set_quick_drawer_open(true);
    drawer_ui.drawer.quick_opened_at = None;
    let online_game = GameSnapshot {
        in_match: true,
        offline_cheats: Some(cheats),
        ..game()
    };
    let online_root = game_frame_at(&mut drawer_ui, &online_game, (1600, 1400));
    click(&mut drawer_ui, &online_root, "Cheats");
    let cheats_view = game_frame_at(&mut drawer_ui, &online_game, (1600, 1400));
    assert!(
        label(&cheats_view, "OFFLINE CHEATS (GAMESHARK)").is_none(),
        "offline cheats section must be hidden during online matches"
    );
    assert!(label(
        &cheats_view,
        "Offline cheats are disabled during online matches."
    )
    .is_some());
}

#[test]
fn unloadable_save_slot_displays_honest_reason_per_failure_kind() {
    use crate::couch::UnloadableReason;

    for (reason, expected) in [
        (
            UnloadableReason::OlderVersion,
            "Made with an older fn64. Your in-game save is safe.",
        ),
        (
            UnloadableReason::DifferentCheats,
            "Made with different cheats. Your in-game save is safe.",
        ),
        (
            UnloadableReason::DifferentGame,
            "Belongs to a different game. Your in-game save is safe.",
        ),
        (
            UnloadableReason::Damaged,
            "Save state file is damaged. Your in-game save is safe.",
        ),
    ] {
        let mut ui = CouchUi::new();
        ui.open_saves_subview();
        ui.drawer.quick_opened_at = None;

        let snap = GameSnapshot {
            save_states: Some(SaveStates {
                availability: SaveStatesAvailability::Available,
                active: StateSlot::One,
                cards: [
                    SlotCardState::Filled {
                        thumbnail: None,
                        relative_time: "5 days ago",
                        absolute_time: "2026-12-23 10:00:00 UTC",
                        play_time: None,
                        loadable: false,
                    },
                    SlotCardState::Empty,
                    SlotCardState::Empty,
                    SlotCardState::Empty,
                ],
                unloadable_reasons: [Some(reason), None, None, None],
                ..SaveStates::default()
            }),
            ..game()
        };

        let frame = game_frame_at(&mut ui, &snap, (1600, 1200));
        assert!(
            label(&frame, expected).is_some(),
            "reason {reason:?} must display {expected:?}"
        );
        if reason != UnloadableReason::OlderVersion {
            assert!(
                label(&frame, "Made with an older fn64. Your in-game save is safe.").is_none(),
                "reason {reason:?} must NOT falsely claim older fn64"
            );
        }
    }
}

#[test]
fn online_cheats_preflight_lobby_drawer_and_pill_disclose_active_names_read_only() {
    let names = ["Boost".to_owned(), "Extra time".to_owned()];
    let mut ui = multiplayer_tab();
    let off = "Cheats: Off (host disallowed)";
    let active = "Host Cheats Active (2): Boost, Extra time";
    let enable = "Host Cheats: Off";
    let host = RoomInfo {
        host_cheats: Some(Ok(&names)),
        ..hosted()
    };
    let snap = lobby(host);
    let frame = home_frame(&mut ui, &snap);
    assert!(label(&frame, enable).is_some());
    click(&mut ui, &frame, enable);
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetHostCheats(true)]
    );

    for (labels, status, action) in [
        (&names[..], active, "Join with Host Cheats"),
        (&[][..], off, "Join Room"),
    ] {
        let guest = RoomInfo {
            cheat_labels: labels,
            is_host: false,
            members: &[],
            review_policy: Some([6; 32]),
            ..host
        };
        let snap = lobby(guest);
        let frame = home_frame(&mut ui, &snap);
        assert!(label(&frame, status).is_some());
        assert!(label(&frame, enable).is_none());
        click(&mut ui, &frame, action);
        assert_eq!(
            home_frame(&mut ui, &snap).commands,
            [CouchCommand::ConfirmRoomPolicy([6; 32])]
        );

        for is_host in [true, false] {
            let mut drawer = CouchUi::new();
            let room = RoomInfo {
                phase: RoomPhase::Playing,
                is_host,
                review_policy: None,
                ..guest
            };
            let playing = GameSnapshot {
                room: Some(room),
                in_match: true,
                ..game()
            };
            let frame = game_frame(&mut drawer, &playing);
            assert_eq!(
                label(&frame, "Host Cheats Active (2)").is_some(),
                !labels.is_empty()
            );
            drawer.open_online_room_subview();
            drawer.drawer.quick_opened_at = None;
            let frame = game_frame_at(&mut drawer, &playing, (1600, 1400));
            assert!(label(&frame, status).is_some());
            assert!(label(&frame, enable).is_none());
            assert!(label(&frame, "Turn Cheats Off").is_none());
            if !is_host {
                assert!(label(&frame, "Controlled by host").is_some());
            } else if !labels.is_empty() {
                assert!(label(&frame, "Active for all players").is_some());
            }
        }
    }
}

#[test]
fn home_engine_status_pills_cover_all_states_portable_preview_and_one_click_build() {
    use crate::couch::PORTABLE_PREVIEW_ENGINE_NOTE;
    use std::time::Duration;

    let mut ui = CouchUi::new();
    let games = [
        CouchGame {
            id: "a",
            title: "Alpha Racer",
            raw_title: None,
            genre: Some("Racing"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("NTSC"),
            disambiguator: None,
            content_hash: "01",
            native: NativeStatus::Ready,
            native_elapsed: None,
            recent: true,
            available: true,
            launch_route: LaunchRoute::CachedNative,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "b",
            title: "Beta Quest",
            raw_title: None,
            genre: Some("Adventure"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("NTSC"),
            disambiguator: None,
            content_hash: "02",
            native: NativeStatus::Compiling,
            native_elapsed: Some(Duration::from_secs(42)),
            recent: false,
            available: true,
            launch_route: LaunchRoute::BuildingAndWait,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "c",
            title: "Gamma Drift",
            raw_title: None,
            genre: Some("Action"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("NTSC"),
            disambiguator: None,
            content_hash: "03",
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            recent: false,
            available: true,
            launch_route: LaunchRoute::Dynamic {
                reason: "Instant Play ready",
                background_note: None,
            },
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
    ];
    let snap = CouchHomeSnapshot {
        games: &games,
        automatic_native: Some(true),
        ..home()
    };
    // Focused game "a" shows Ready in the bottom launch dock, with zero per-card badges.
    let frame = home_frame(&mut ui, &snap);
    assert!(label(&frame, "Ready").is_some());
    assert!(label(&frame, "Compiling...").is_none());
    assert!(label(&frame, "Build Native").is_none());
    assert!(label(&frame, "Instant Play").is_none());

    // Selecting "b" surfaces live Compiling... status in the bottom launch dock.
    assert!(ui.select_game("b"));
    let frame_b = home_frame(&mut ui, &snap);
    assert!(label(&frame_b, "Compiling...").is_some());

    // Selecting "c" shows Needs Setup in the dock and Build Native in Options.
    assert!(ui.select_game("c"));
    let frame_c = home_frame(&mut ui, &snap);
    assert!(label(&frame_c, "Needs Setup").is_some());
    assert!(label(&frame_c, "Instant Play").is_none());
    let opt_frame = open_home_menu(&mut ui, &snap, "Options");
    click(&mut ui, &opt_frame, "Build Native");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::CompileNative { id: "c".into() }]
    );

    // Portable preview build with no bundled native compiler shows Needs Setup + honest 1-line note
    // in Options and Settings and never offers a bogus Build Native button or Instant Play badge.
    let portable_games = [CouchGame {
        native: NativeStatus::Unavailable,
        native_elapsed: None,
        ..GAMES[0]
    }];
    let portable = CouchHomeSnapshot {
        games: &portable_games,
        automatic_native: None,
        engine_unavailable_note: Some(PORTABLE_PREVIEW_ENGINE_NOTE),
        ..home()
    };
    let mut portable_ui = CouchUi::new();
    let frame = open_home_menu(&mut portable_ui, &portable, "Options");
    assert!(label(&frame, "Needs Setup").is_some());
    assert!(label(&frame, "Instant Play").is_none());
    assert!(label(&frame, PORTABLE_PREVIEW_ENGINE_NOTE).is_some());
    assert!(label(&frame, "Build Native").is_none());
}

#[test]
fn quick_drawer_engine_status_pills_cover_all_four_states_and_one_click_actions() {
    use crate::couch::PORTABLE_PREVIEW_ENGINE_NOTE;
    use std::time::Duration;

    let mut ui = CouchUi::new();
    ui.set_drawer_open(false);
    ui.set_quick_drawer_open(true);

    // 1. Native running.
    let native_snap = GameSnapshot {
        engine: EngineMode::LocalNativeAot,
        native: NativeStatus::Ready,
        ..game()
    };
    let frame = game_frame(&mut ui, &native_snap);
    assert!(label(&frame, "Native").is_some());
    assert!(label(&frame, "Build Native").is_none());
    assert!(label(&frame, "Restart in Native").is_none());

    // 2. Compiling... in background during compatibility fallback.
    let building_snap = GameSnapshot {
        engine: EngineMode::InstantPlay,
        native: NativeStatus::Compiling,
        native_elapsed: Some(Duration::from_secs(19)),
        ..game()
    };
    let frame = game_frame(&mut ui, &building_snap);
    assert!(label(&frame, "Compiling...").is_some());
    assert!(label(&frame, "Instant Play").is_none());
    assert!(label(&frame, "Build Native").is_none());
    assert!(label(&frame, "Restart in Native").is_none());

    // 3. Native Ready (Restart) with 1-click Restart in Native action.
    let ready_snap = GameSnapshot {
        engine: EngineMode::InstantPlay,
        native: NativeStatus::Ready,
        in_match: false,
        ..game()
    };
    let frame = game_frame(&mut ui, &ready_snap);
    assert!(label(&frame, "Native Ready (Restart)").is_some());
    assert!(label(&frame, "Restart in Native").is_some());
    click(&mut ui, &frame, "Restart in Native");
    assert_eq!(
        game_frame(&mut ui, &ready_snap).commands,
        [CouchCommand::SetEngineMode(EngineMode::LocalNativeAot)]
    );

    // 3b. Native Ready during an online match blocks Restart in Native honestly.
    let in_match_snap = GameSnapshot {
        in_match: true,
        ..ready_snap
    };
    let frame = game_frame(&mut ui, &in_match_snap);
    assert!(label(&frame, "Native Ready (Restart)").is_some());
    assert!(label(&frame, "Restart in Native").is_none());
    assert!(label(&frame, "Leave the match to restart in native.").is_some());

    // 4a. Compatibility fallback with native compiler available -> 1-click Build Native button.
    let instant_buildable = GameSnapshot {
        engine: EngineMode::InstantPlay,
        native: NativeStatus::InstantReady,
        automatic_native: Some(false),
        ..game()
    };
    let frame = game_frame(&mut ui, &instant_buildable);
    assert!(label(&frame, "Compatibility Fallback").is_some());
    assert!(label(&frame, "Instant Play").is_none());
    assert!(label(&frame, "Build Native").is_some());
    click(&mut ui, &frame, "Build Native");
    assert_eq!(
        game_frame(&mut ui, &instant_buildable).commands,
        [CouchCommand::SetEngineMode(EngineMode::LocalNativeAot)]
    );

    // 4b. Portable preview build (no native compiler bundled) -> Needs Setup + honest note.
    let portable_snap = GameSnapshot {
        engine: EngineMode::InstantPlay,
        native: NativeStatus::Unavailable,
        native_unavailable_note: Some(PORTABLE_PREVIEW_ENGINE_NOTE),
        automatic_native: None,
        ..game()
    };
    let frame = game_frame(&mut ui, &portable_snap);
    assert!(label(&frame, "Needs Setup").is_some());
    assert!(label(&frame, "Instant Play").is_none());
    assert!(label(&frame, PORTABLE_PREVIEW_ENGINE_NOTE).is_some());
    assert!(label(&frame, "Build Native").is_none());
    assert!(label(&frame, "Restart in Native").is_none());
}

#[test]
fn layer1_dynamic_genre_pills_rename_options_and_adaptive_hints_work_end_to_end() {
    let mut ui = CouchUi::new();
    let games = [
        CouchGame {
            id: "a",
            title: "Hamlet Kart",
            raw_title: Some("HAMLET_KART_U"),
            genre: Some("Racing"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Recently played"),
            disambiguator: None,
            content_hash: "01",
            native: NativeStatus::Ready,
            native_elapsed: None,
            recent: true,
            available: true,
            launch_route: LaunchRoute::CachedNative,
            favorite: true,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "b",
            title: "Blocks Flash",
            raw_title: Some("BLOCKS_FLASH_HB"),
            genre: Some("Puzzle"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("Added by you"),
            disambiguator: None,
            content_hash: "02",
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            recent: false,
            available: true,
            launch_route: LaunchRoute::Dynamic {
                reason: "Instant Play",
                background_note: None,
            },
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
    ];
    let snap = CouchHomeSnapshot {
        games: &games,
        glyph_set: InputGlyphSet::KeyboardMouse,
        ..home()
    };

    // 1. Dynamic genre pills only show genres present in the library.
    let frame = home_frame(&mut ui, &snap);
    assert!(label(&frame, "All").is_some());
    assert!(label(&frame, "Favorites").is_some());
    assert!(label(&frame, "Puzzle").is_some());
    assert!(label(&frame, "Racing").is_some());
    assert!(label(&frame, "Sports").is_none());
    // Keyboard legend shown, gamepad bumpers hidden.
    assert!(label(&frame, "Enter").is_some());
    assert!(label(&frame, "LB").is_none());

    // 2. Raw ROM title remains searchable even when clean display title differs.
    ui.set_search_query("BLOCKS_FLASH_HB");
    let search_frame = home_frame(&mut ui, &snap);
    assert_eq!(ui.selected_game_id(), Some("b"));
    assert!(label(&search_frame, "Blocks Flash").is_some());
    assert!(label(&search_frame, "Hamlet Kart").is_none());
    ui.set_search_query("");
    home_frame(&mut ui, &snap);

    // 3. Options popover exposes raw title and emits SetGameTitle / SetGameGenre.
    assert!(ui.select_game("a"));
    let opts = open_home_menu(&mut ui, &snap, "Options");
    assert!(label(&opts, "ROM name: HAMLET_KART_U").is_some());
    click(&mut ui, &opts, "Reset");
    let cmds = home_frame(&mut ui, &snap).commands;
    assert_eq!(
        cmds,
        [CouchCommand::SetGameTitle {
            id: "a".into(),
            title: None,
        }]
    );

    // Close the Options popover before testing Library Filter Row navigation.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    home_frame(&mut ui, &snap);

    // 4. Switching to gamepad input shows gamepad glyphs and allows navigating
    //    Up into the Filter Row to activate the dynamic Puzzle genre pill.
    let gp_snap = CouchHomeSnapshot {
        glyph_set: InputGlyphSet::StandardAbxy,
        ..snap
    };
    let gp_frame = home_frame(&mut ui, &gp_snap);
    assert!(label(&gp_frame, "LB").is_some());
    assert!(label(&gp_frame, "RB").is_some());
    assert!(label(&gp_frame, "Switch Tab").is_some());
    assert!(label(&gp_frame, "Enter").is_none());
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up)); // Filter Row: All
    home_frame(&mut ui, &gp_snap);
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right)); // Favorites
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right)); // Puzzle
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    home_frame(&mut ui, &gp_snap);
    assert_eq!(ui.selected_game_id(), Some("b"));
}

#[test]
fn b1_options_popover_fits_couch_tv_720p_and_exposes_native_controls() {
    use crate::couch::UiScaleMode;

    let couch_vp = (1280, 720);
    let run_couch = |ui: &mut CouchUi, snap: &CouchHomeSnapshot<'_>| -> CouchFrame {
        let mut first = ui.run_home(couch_vp, 1.0, snap);
        first.full_output.textures_delta.clear();
        let mut frame = ui.run_home(couch_vp, 1.0, snap);
        frame.full_output.textures_delta.clear();
        frame.commands.splice(0..0, first.commands);
        frame
    };

    for (native, expected_control, expected_cmd) in [
        (
            NativeStatus::InstantReady,
            "Build Native",
            CouchCommand::CompileNative {
                id: "a".to_owned(),
            },
        ),
        (
            NativeStatus::Declined,
            "Use Native",
            CouchCommand::ChooseEngine {
                id: "a".to_owned(),
                mode: EngineMode::LocalNativeAot,
            },
        ),
        (
            NativeStatus::Compiling,
            "Stop Building",
            CouchCommand::StopNative {
                id: "a".to_owned(),
            },
        ),
    ] {
        let games = [CouchGame {
            native,
            ..GAMES[0]
        }];
        let snap = CouchHomeSnapshot {
            games: &games,
            glyph_set: InputGlyphSet::StandardAbxy,
            ..home()
        };
        let mut ui = CouchUi::new();
        ui.context().global_style_mut(|s| {
            s.animation_time = 0.0;
            s.scroll_animation = egui::style::ScrollAnimation::none();
        });
        ui.set_ui_scale_mode(UiScaleMode::Tv);
        let frame = run_couch(&mut ui, &snap);
        click(&mut ui, &frame, "Options");
        let _open = run_couch(&mut ui, &snap);
        assert!(ui.home.options_open, "{native:?}: popover should be open");

        // Verify the popover area stays strictly inside 853.33x480 logical bounds.
        let popover_rect = ui
            .context()
            .memory(|m| m.area_rect(egui::Id::new("fn64-game-options-popover")))
            .expect("options popover area rect");
        assert!(
            popover_rect.top() >= 0.0 && popover_rect.bottom() <= 480.0 + 0.5,
            "{native:?}: options popover overflows 480pt height: {popover_rect:?}"
        );
        assert!(
            popover_rect.left() >= 0.0 && popover_rect.right() <= 854.0,
            "{native:?}: options popover overflows 853pt width: {popover_rect:?}"
        );

        // Hover inside the popover, then scroll so bottom native controls are visible and clickable.
        let scroll_pos = popover_rect.center();
        ui.push_event(egui::Event::PointerMoved(scroll_pos));
        let _hovered = run_couch(&mut ui, &snap);
        ui.push_event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::Vec2::ZERO,
            phase: egui::TouchPhase::Start,
            modifiers: egui::Modifiers::NONE,
        });
        ui.push_event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -500.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        });
        let scrolled = run_couch(&mut ui, &snap);
        let ctrl_pos = label(&scrolled, expected_control)
            .unwrap_or_else(|| panic!("{native:?}: missing {expected_control:?} after scroll"));
        assert!(
            popover_rect.contains(ctrl_pos),
            "{native:?}: {expected_control:?} at {ctrl_pos:?} outside popover {popover_rect:?}"
        );
        click(&mut ui, &scrolled, expected_control);
        let clicked = run_couch(&mut ui, &snap);
        assert!(
            clicked.commands.contains(&expected_cmd),
            "{native:?}: clicking {expected_control:?} did not emit {expected_cmd:?}; got {:?}",
            clicked.commands
        );
    }
}

#[test]
fn b2_gamepad_options_toggles_home_popover_and_is_ignored_in_text_edit_or_in_game() {
    let mut ui = CouchUi::new();
    let snap = CouchHomeSnapshot {
        glyph_set: InputGlyphSet::StandardAbxy,
        ..home()
    };
    home_frame(&mut ui, &snap);
    assert!(!ui.home.options_open);

    // 1. West button toggles focused game Options open and closed on Home Library.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Options));
    assert!(ui.home.options_open);
    let open_frame = home_frame(&mut ui, &snap);
    assert!(label(&open_frame, "Display title").is_some());

    // 2. While a TextEdit inside Options has focus, GamepadNavEvent::Options is ignored.
    let edit_pos = label(&open_frame, "Alpha Racer").unwrap();
    let _ = edit_pos;
    let text_id = ui
        .context()
        .memory(|m| m.area_rect(egui::Id::new("fn64-game-options-popover")));
    assert!(text_id.is_some());
    // Focus the search field via search_open + focus_search_next_frame to test text editing guard.
    ui.home.options_open = false;
    ui.home.search_open = true;
    ui.home.focus_search_next_frame = true;
    home_frame(&mut ui, &snap);
    assert!(ui.wants_keyboard_input(), "search TextEdit should hold focus");
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::Options));
    assert!(!ui.home.options_open);

    // Clear text focus, open Options via gamepad, then toggle it back closed.
    ui.release_focus();
    ui.home.search_open = false;
    home_frame(&mut ui, &snap);
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Options));
    assert!(ui.home.options_open);
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Options));
    assert!(!ui.home.options_open);

    // 3. Entering gameplay clears any open Home Options popover and ignores GamepadNavEvent::Options.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Options));
    assert!(ui.home.options_open);
    game_frame(&mut ui, &game());
    assert!(
        !ui.home.options_open,
        "transitioning to gameplay must clear Home options_open"
    );
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::Options));
    assert!(!ui.home.options_open);
}

#[test]
fn b3_down_from_above_empty_cell_in_uneven_last_row_clamps_to_last_game() {
    use crate::couch::UiScaleMode;

    let make_game = |id: &'static str, title: &'static str| CouchGame {
        id,
        title,
        ..GAMES[0]
    };
    let eight_games = [
        make_game("g0", "Game 0"),
        make_game("g1", "Game 1"),
        make_game("g2", "Game 2"),
        make_game("g3", "Game 3"),
        make_game("g4", "Game 4"),
        make_game("g5", "Game 5"),
        make_game("g6", "Game 6"),
        make_game("g7", "Game 7"),
    ];

    // Case 1: 6 games in 4 columns (Desktop 1280x760 @ 1.0x).
    // Row 0: [g0, g1, g2, g3], Row 1: [g4, g5, _, _].
    // Down from g2 (index 2) must clamp to g5 (index 5), not eject from the grid.
    let mut desktop_ui = CouchUi::new();
    let six_snap = CouchHomeSnapshot {
        games: &eight_games[..6],
        ..home()
    };
    let run_at = |ui: &mut CouchUi, vp: (u32, u32), snap: &CouchHomeSnapshot<'_>| {
        for _ in 0..2 {
            ui.run_home(vp, 1.0, snap)
                .full_output
                .textures_delta
                .clear();
        }
    };
    run_at(&mut desktop_ui, (1280, 760), &six_snap);
    assert_eq!(desktop_ui.home.grid_columns(), 4);
    assert!(desktop_ui.select_game("g2"));
    run_at(&mut desktop_ui, (1280, 760), &six_snap);
    assert!(desktop_ui.handle_gamepad_nav(GamepadNavEvent::Down));
    run_at(&mut desktop_ui, (1280, 760), &six_snap);
    assert_eq!(desktop_ui.selected_game_id(), Some("g5"));
    assert_eq!(desktop_ui.context().memory(|m| m.focused()), None);

    // Case 2: 8 games in 3 columns (TV 1280x720 @ 1.5x = 853x480 logical).
    // Row 0: [g0, g1, g2], Row 1: [g3, g4, g5], Row 2: [g6, g7, _].
    // Down from g5 (index 5) must clamp to g7 (index 7), not eject from the grid.
    let mut couch_ui = CouchUi::new();
    couch_ui.set_ui_scale_mode(UiScaleMode::Tv);
    let eight_snap = CouchHomeSnapshot {
        games: &eight_games,
        ..home()
    };
    run_at(&mut couch_ui, (1280, 720), &eight_snap);
    assert_eq!(couch_ui.home.grid_columns(), 3);
    assert!(couch_ui.select_game("g5"));
    run_at(&mut couch_ui, (1280, 720), &eight_snap);
    assert!(couch_ui.handle_gamepad_nav(GamepadNavEvent::Down));
    run_at(&mut couch_ui, (1280, 720), &eight_snap);
    assert_eq!(couch_ui.selected_game_id(), Some("g7"));
    assert_eq!(couch_ui.context().memory(|m| m.focused()), None);
}

#[test]
fn layer2_esc_command_rail_geometry_and_couch_tv_853x480_bounds_have_zero_overflow() {
    use crate::couch::{GameAudio, UiScaleMode};

    let make_snap = |glyph_set| GameSnapshot {
        game_title: Some("Hamlet Kart"),
        engine: EngineMode::LocalNativeAot,
        native: NativeStatus::Ready,
        fps: Some(60.0),
        glyph_set,
        game_audio: Some(GameAudio {
            volume_percent: 80,
            muted: false,
        }),
        save_states: Some(SaveStates {
            availability: SaveStatesAvailability::Available,
            active: StateSlot::One,
            bindings: SaveStateBindings {
                save_key: Some("F5"),
                load_key: Some("F9"),
                note: None,
            },
            cards: [
                SlotCardState::Filled {
                    thumbnail: None,
                    relative_time: "2m ago",
                    absolute_time: "2026-12-30 13:40:00 UTC",
                    play_time: Some("01:14"),
                    loadable: true,
                },
                SlotCardState::Empty,
                SlotCardState::Empty,
                SlotCardState::Empty,
            ],
            ..SaveStates::default()
        }),
        ..game()
    };

    for (mode, viewport, glyph_set, expected_logical_w, expected_logical_h, expected_legend) in [
        (
            UiScaleMode::Compact,
            (1280, 760),
            InputGlyphSet::KeyboardMouse,
            1280.0f32,
            760.0f32,
            &["Esc Resume", "F5 Save", "F9 Load"][..],
        ),
        (
            UiScaleMode::Couch,
            (1280, 720),
            InputGlyphSet::KeyboardMouse,
            1280.0f32 / 1.25,
            720.0f32 / 1.25,
            &["Esc Resume", "F5 Save", "F9 Load"][..],
        ),
        (
            UiScaleMode::Tv,
            (1280, 720),
            InputGlyphSet::StandardAbxy,
            1280.0f32 / 1.5,
            720.0f32 / 1.5,
            &["A Select", "B Resume"][..],
        ),
    ] {
        let mut ui = CouchUi::new();
        ui.set_ui_scale_mode(mode);
        ui.set_quick_drawer_open(true);
        ui.drawer.quick_opened_at = None;
        let snap = make_snap(glyph_set);
        let frame = game_frame_at(&mut ui, &snap, viewport);

        assert!(!ui.drawer_open(), "no overlapping docked drawer");
        let rail = ui.last_quick_rect.expect("rail rect cached");
        assert!((rail.width() - 320.0).abs() < 1.0, "{mode:?}: {rail:?}");
        assert!((rail.right() - expected_logical_w).abs() < 1.0);
        assert!((rail.height() - expected_logical_h).abs() < 1.0);

        for required in [
            "Hamlet Kart",
            "Native",
            "60 FPS",
            "Resume",
            "Save States",
            "Display",
            "Audio",
            "Controls",
            "Cheats",
            "Online Room",
            "Quit to Library",
        ]
        .iter()
        .chain(expected_legend.iter())
        {
            let pos = label(&frame, required)
                .unwrap_or_else(|| panic!("{mode:?}: missing or clipped {required:?}"));
            assert!(
                rail.contains(pos),
                "{mode:?}: {required:?} at {pos:?} escaped rail {rail:?}"
            );
        }

        if glyph_set.is_gamepad() {
            for kb_only in ["Esc Resume", "F5 Save", "F9 Load"] {
                assert!(
                    label(&frame, kb_only).is_none(),
                    "gamepad mode must not leak {kb_only:?}"
                );
            }
        }
    }
}

#[test]
fn layer2_display_drill_in_segmented_pills_toggles_reset_and_live_readout() {
    use crate::couch::{
        EnhancementsState, FeatureAvailability, GameAspect, InternalResolution, ViewFilter,
        VisualPreset, VisualsState,
    };

    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let snap = GameSnapshot {
        game_title: Some("Hamlet Kart"),
        fps: Some(60.0),
        visuals: VisualsState {
            resolution: InternalResolution::Double,
            predicted_raster: Some((1280, 960)),
            aspect: GameAspect::FourThree,
            filter: ViewFilter::Clean,
            msaa: crate::MsaaMode::X4,
            ..Default::default()
        },
        enhancements: Some(EnhancementsState {
            widescreen: FeatureAvailability::Available,
            studio_monitor_crt_availability: FeatureAvailability::Available,
            solo_screen_crop_availability: FeatureAvailability::Available,
            ..Default::default()
        }),
        live_stats: Some(LiveStats {
            present_fps: Some(60.0),
            predicted_raster: Some((1280, 960)),
            graphics_backend: Some("Metal"),
            ..Default::default()
        }),
        can_restore: true,
        ..game()
    };

    let root = game_frame_at(&mut ui, &snap, (1280, 760));
    click(&mut ui, &root, "Display");
    let display = game_frame_at(&mut ui, &snap, (1280, 760));

    for expected in [
        "Display",
        "Reset",
        "Visual Preset",
        "Authentic",
        "Crisp HD",
        "Remaster",
        "Resolution",
        "1x",
        "2x",
        "4x",
        "Aspect Ratio",
        "4:3",
        "16:9",
        "Anti-Aliasing",
        "Off",
        "4x MSAA",
        "CRT Filter",
        "Widescreen HUD / Solo Crop",
        "1280x960",
        "60.0 FPS",
        "Metal",
        "Esc Back",
        "Changes apply live",
    ] {
        assert!(label(&display, expected).is_some(), "missing {expected:?}");
    }

    for (btn, cmd) in [
        ("Authentic", CouchCommand::ApplyPreset(VisualPreset::Original)),
        ("Remaster", CouchCommand::ApplyPreset(VisualPreset::Remaster)),
        ("4x", CouchCommand::SetResolution(InternalResolution::Quadruple)),
        ("16:9", CouchCommand::SetAspect(GameAspect::Wide16x9)),
        ("Off", CouchCommand::SetMsaa(crate::MsaaMode::Off)),
        ("CRT Filter", CouchCommand::SetFilter(ViewFilter::StudioMonitorCrt)),
        ("Widescreen HUD / Solo Crop", CouchCommand::ToggleSoloScreenCrop),
        ("Reset", CouchCommand::RestorePreset),
    ] {
        click(&mut ui, &display, btn);
        assert_eq!(
            game_frame_at(&mut ui, &snap, (1280, 760)).commands,
            [cmd],
            "{btn}"
        );
    }
}

#[test]
fn layer2_save_states_battery_save_reveal_and_export_without_live_import() {
    let mut ui = CouchUi::new();
    ui.open_saves_subview();
    ui.drawer.quick_opened_at = None;
    let mut snap = GameSnapshot {
        save_chip: Some("EEPROM 16K"),
        save_states: Some(SaveStates {
            availability: SaveStatesAvailability::Available,
            active: StateSlot::One,
            cards: [SlotCardState::Empty; 4],
            ..SaveStates::default()
        }),
        ..game()
    };

    for in_match in [false, true] {
        snap.in_match = in_match;
        let frame = game_frame_at(&mut ui, &snap, (1280, 1800));
        assert!(label(&frame, "BATTERY SAVE").is_some());
        assert!(
            label(&frame, "Import").is_none(),
            "in-game Battery Save card must not expose live-mount Import (in_match={in_match})"
        );
        assert!(
            label(&frame, "Quit to Library or use fn64 saves import to import.").is_some(),
            "missing offline import guidance note (in_match={in_match})"
        );
        for (btn, cmd) in [
            ("Reveal", CouchCommand::ShowSaveFiles { id: None }),
            ("Export", CouchCommand::ExportBatterySave),
        ] {
            click(&mut ui, &frame, btn);
            assert_eq!(
                game_frame_at(&mut ui, &snap, (1280, 1800)).commands,
                [cmd],
                "{btn} (in_match={in_match})"
            );
        }
    }
}

#[test]
fn layer2_all_six_one_level_drill_ins_and_back_navigation() {
    use crate::couch::{GameAudio, UiScaleMode};

    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let snap = GameSnapshot {
        game_title: Some("Hamlet Kart"),
        game_audio: Some(GameAudio {
            volume_percent: 80,
            muted: false,
        }),
        save_states: Some(SaveStates {
            availability: SaveStatesAvailability::Available,
            active: StateSlot::One,
            cards: [SlotCardState::Empty; 4],
            ..SaveStates::default()
        }),
        ..game()
    };

    let subviews = [
        ("Save States", "MANUAL SLOTS"),
        ("Display", "Visual Preset"),
        ("Audio", "Game Volume"),
        ("Controls", "CONTROLLER PORT"),
        ("Cheats", "Offline cheats are disabled during online matches."),
        ("Online Room", "Solo Screen Crop"),
    ];

    for (row, marker) in subviews {
        let root = game_frame_at(&mut ui, &snap, (1280, 1000));
        assert!(!ui.in_quick_subview());
        click(&mut ui, &root, row);
        let sub = game_frame_at(&mut ui, &snap, (1280, 1000));
        assert!(ui.in_quick_subview(), "clicking {row} must drill in");
        assert!(
            label(&sub, marker).is_some(),
            "missing {marker:?} inside {row} sub-panel"
        );
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let back = game_frame_at(&mut ui, &snap, (1280, 1000));
        assert!(!ui.in_quick_subview(), "Back from {row} returns to Root");
        assert!(label(&back, "Resume").is_some());
    }

    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    assert!(!ui.quick_drawer_open(), "Back at Root closes Command Rail");

    // Couch TV 720p (1280x720 at 1.5x -> 853.33x480 logical): verify all 6
    // drill-in subviews render cleanly inside the 320px rail bounds with zero
    // horizontal/vertical escape.
    let mut tv_ui = CouchUi::new();
    tv_ui.set_ui_scale_mode(UiScaleMode::Tv);
    tv_ui.set_quick_drawer_open(true);
    tv_ui.drawer.quick_opened_at = None;
    let tv_snap = GameSnapshot {
        glyph_set: InputGlyphSet::StandardAbxy,
        ..snap
    };
    let expected_w = 1280.0f32 / 1.5;
    let expected_h = 720.0f32 / 1.5;
    for (row, marker) in subviews {
        let root = game_frame_at(&mut tv_ui, &tv_snap, (1280, 720));
        click(&mut tv_ui, &root, row);
        let sub = game_frame_at(&mut tv_ui, &tv_snap, (1280, 720));
        assert!(tv_ui.in_quick_subview(), "Couch TV: {row} must drill in");
        let rail = tv_ui.last_quick_rect.expect("Couch TV rail rect cached");
        assert!((rail.width() - 320.0).abs() < 1.0, "{row}: {rail:?}");
        assert!((rail.right() - expected_w).abs() < 1.0, "{row}: {rail:?}");
        assert!((rail.height() - expected_h).abs() < 1.0, "{row}: {rail:?}");
        let header_pos = label(&sub, row)
            .unwrap_or_else(|| panic!("Couch TV 853x480: missing header {row:?}"));
        assert!(
            rail.contains(header_pos),
            "Couch TV 853x480: header {row:?} at {header_pos:?} escaped {rail:?}"
        );
        let marker_pos = label(&sub, marker)
            .unwrap_or_else(|| panic!("Couch TV 853x480: missing {marker:?} in {row:?}"));
        assert!(
            rail.contains(marker_pos),
            "Couch TV 853x480: {marker:?} at {marker_pos:?} escaped {rail:?}"
        );
        let back_hint = label(&sub, "Esc Back")
            .or_else(|| label(&sub, "B Back"))
            .unwrap_or_else(|| panic!("Couch TV 853x480: missing Back footer in {row:?}"));
        assert!(
            rail.contains(back_hint),
            "Couch TV 853x480: Back footer at {back_hint:?} escaped {rail:?}"
        );
        for clipped in &sub.full_output.shapes {
            if let egui::Shape::Text(shape) = &clipped.shape {
                let visible = shape.visual_bounding_rect().intersect(clipped.clip_rect);
                if visible.is_positive() {
                    assert!(
                        visible.left() >= rail.left() - 1.0
                            && visible.right() <= rail.right() + 1.0
                            && visible.top() >= rail.top() - 1.0
                            && visible.bottom() <= rail.bottom() + 1.0,
                        "Couch TV 853x480 ({row}): text {:?} visible rect {visible:?} escaped rail {rail:?}",
                        shape.galley.text()
                    );
                }
            }
        }
        assert!(tv_ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = game_frame_at(&mut tv_ui, &tv_snap, (1280, 720));
    }
}

#[test]
fn layer2_carryover_gamepad_options_blocked_during_launch_card() {
    let mut ui = CouchUi::new();
    let launching = building(NativeStatus::Compiling);
    home_frame(&mut ui, &launching);
    assert!(ui.launching);
    assert!(!ui.home.options_open);
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::Options));
    assert!(
        !ui.home.options_open,
        "gamepad West/Options must not open options_open during LaunchCard"
    );
}

fn home_frame_at(ui: &mut CouchUi, snapshot: &CouchHomeSnapshot<'_>, vp: (u32, u32)) -> CouchFrame {
    let mut frame = ui.run_home(vp, 1.0, snapshot);
    frame.full_output.textures_delta.clear();
    frame
}

#[test]
fn layer3_free_games_shelf_desktop_and_couch_tv_bounds_and_actions() {
    use crate::couch::model::{
        HomebrewCatalogState, HomebrewGameItem, HomebrewInstallStatus, HomebrewShelfUi,
    };

    let entries = [
        HomebrewGameItem {
            id: "hamlet-kart",
            title: "Hamlet Kart",
            author: "themisterdragon",
            genre: "Kart Racing",
            license: "GPL-3.0",
            summary: Some("1-4P Shakespeare-themed kart racer."),
            size_bytes: 4_767_744,
            format: "z64",
            status: HomebrewInstallStatus::Installed {
                shelf_game_id: "/roms/Hamlet Kart.z64",
            },
            cover: None,
        },
        HomebrewGameItem {
            id: "baja-challenge",
            title: "Baja Challenge",
            author: "andre-bismara",
            genre: "Off-Road Racing",
            license: "Apache-2.0",
            summary: Some("Desert rally racing showcase."),
            size_bytes: 8_388_608,
            format: "z64",
            status: HomebrewInstallStatus::Downloading {
                received_bytes: 4_194_304,
                total_bytes: 8_388_608,
            },
            cover: None,
        },
        HomebrewGameItem {
            id: "blocks-flash",
            title: "Blocks Flash",
            author: "AndreSparvolli",
            genre: "Puzzle",
            license: "MIT",
            summary: Some("Fast falling-block puzzle game."),
            size_bytes: 1_572_864,
            format: "z64",
            status: HomebrewInstallStatus::Available,
            cover: None,
        },
    ];

    let snap = CouchHomeSnapshot {
        homebrew: Some(HomebrewShelfUi {
            open: true,
            catalog: HomebrewCatalogState::Ready,
            entries: &entries,
            busy_id: None,
            notice: None,
        }),
        ..home()
    };

    // Desktop 1280x760: renders in-tab under live top bar, exposes trust note + Play/Cancel/Install.
    let mut ui = CouchUi::new();
    let _ = home_frame_at(&mut ui, &snap, (1280, 760));
    let frame = home_frame_at(&mut ui, &snap, (1280, 760));
    assert!(ui.free_games_modal_open());
    for expected in [
        "Free Open-Source Games",
        "Curated open-source N64 games. Direct GitHub HTTPS downloads verified with SHA-256.",
        "Hamlet Kart",
        "GPL-3.0",
        "Installed",
        "Play",
        "Baja Challenge",
        "Cancel",
        "Blocks Flash",
        "MIT",
        "Install",
    ] {
        assert!(label(&frame, expected).is_some(), "desktop missing {expected:?}");
    }

    // Clicking Install emits InstallFreeGame.
    click(&mut ui, &frame, "Install");
    assert_eq!(
        home_frame_at(&mut ui, &snap, (1280, 760)).commands,
        [CouchCommand::InstallFreeGame {
            id: "blocks-flash".into()
        }]
    );

    // Clicking Settings tab in the live top bar closes Free Games and switches to Settings.
    click(&mut ui, &frame, "Settings");
    let switch = home_frame_at(&mut ui, &snap, (1280, 760));
    assert_eq!(switch.commands, [CouchCommand::CloseFreeGames]);
    assert_eq!(ui.home_tab(), HomeTab::Settings);

    // TV 720p (1280x720 at 1.5x -> 853.33x480 logical): zero clipped or escaped text.
    let mut tv = CouchUi::new();
    tv.set_ui_scale_mode(UiScaleMode::Tv);
    let tv_snap = CouchHomeSnapshot {
        glyph_set: InputGlyphSet::StandardAbxy,
        ..snap
    };
    let _ = home_frame_at(&mut tv, &tv_snap, (1280, 720));
    let tv_frame = home_frame_at(&mut tv, &tv_snap, (1280, 720));
    let expected_w = 1280.0f32 / 1.5;
    let expected_h = 720.0f32 / 1.5;
    for clipped in &tv_frame.full_output.shapes {
        if let egui::Shape::Text(shape) = &clipped.shape {
            let visible = shape.visual_bounding_rect().intersect(clipped.clip_rect);
            if visible.is_positive() {
                assert!(
                    visible.left() >= -1.0
                        && visible.right() <= expected_w + 1.0
                        && visible.top() >= -1.0
                        && visible.bottom() <= expected_h + 1.0,
                    "Couch TV 853x480 Free Games text {:?} escaped viewport: {visible:?}",
                    shape.galley.text()
                );
            }
        }
    }
    assert!(tv.handle_gamepad_nav(GamepadNavEvent::Back));
    assert_eq!(
        home_frame_at(&mut tv, &tv_snap, (1280, 720)).commands,
        [CouchCommand::CloseFreeGames]
    );
}

#[test]
fn layer3_settings_view_emits_persisted_commands_and_fits_couch_tv_720p() {
    use crate::couch::model::{
        ControllerPreset, GameAspect, GameAudioChange, HomeSettingsUi, LatencyPresetChoice,
        ViewFilter,
    };

    let folders = ["/Users/example/N64", "/Volumes/Retro/Games"];
    let hs = HomeSettingsUi {
        aspect: GameAspect::FourThree,
        filter: ViewFilter::Clean,
        msaa: crate::MsaaMode::Off,
        volume_percent: 80,
        muted: false,
        mute_on_unfocus: false,
        latency_preset: LatencyPresetChoice::Safe,
        controller_preset: ControllerPreset::ModernDualStick,
        deadzone_percent: 15,
        rumble_enabled: true,
        default_roms_dir: "/profile/roms",
        library_folders: &folders,
        app_version: "0.1.0",
        engine_summary: "Native AOT",
    };
    let snap = CouchHomeSnapshot {
        home_settings: Some(hs),
        controller: Some("Pro Pad"),
        automatic_native: Some(true),
        play_while_building: Some(true),
        ..home()
    };

    // Display: Interface Scale emits persisted SetUiScaleMode, plus 16:9, 4x MSAA, CRT.
    let mut ui = CouchUi::new();
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    ui.select_home_tab(HomeTab::Settings);
    let settings_vp = (1280, 900);
    let _ = home_frame_at(&mut ui, &snap, settings_vp);
    let frame = home_frame_at(&mut ui, &snap, settings_vp);

    for expected in [
        "DISPLAY DEFAULTS",
        "AUDIO",
        "CONTROLLERS",
        "LIBRARY & ARTWORK",
        "NATIVE ENGINE",
        "UPDATES & ABOUT",
        "fn64 v0.1.0",
        "P1: Pro Pad",
        "Fetch Box Art Automatically",
        "Compact (1x)",
        "Couch (1.25x)",
        "TV (1.5x)",
    ] {
        assert!(label(&frame, expected).is_some(), "settings missing {expected:?}");
    }

    // Interface Scale emits SetUiScaleMode for persistence across restarts.
    click(&mut ui, &frame, "Couch (1.25x)");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetUiScaleMode(UiScaleMode::Couch)]
    );
    assert_eq!(ui.ui_scale_mode(), UiScaleMode::Couch);
    let couch_settings_frame = home_frame_at(&mut ui, &snap, settings_vp);
    click(&mut ui, &couch_settings_frame, "TV (1.5x)");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetUiScaleMode(UiScaleMode::Tv)]
    );
    assert_eq!(ui.ui_scale_mode(), UiScaleMode::Tv);
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    let frame = home_frame_at(&mut ui, &snap, settings_vp);

    // Display: 16:9, 4x MSAA, CRT.
    click(&mut ui, &frame, "16:9");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetAspect(GameAspect::Wide16x9)]
    );
    click(&mut ui, &frame, "4x MSAA");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetMsaa(crate::MsaaMode::X4)]
    );
    click(&mut ui, &frame, "CRT");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetFilter(ViewFilter::CrtScanlines)]
    );

    // Audio: Mute, Low Latency, Mute when unfocused.
    click(&mut ui, &frame, "Mute");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::GameAudio(GameAudioChange::Mute(true))]
    );
    click(&mut ui, &frame, "Low (40 ms)");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetLatencyPreset(LatencyPresetChoice::Low)]
    );
    click(&mut ui, &frame, "Mute when unfocused");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetMuteOnUnfocus(true)]
    );

    // Controllers: Classic 6-Btn, 15% -> 16% deadzone stepper, Rumble toggle.
    click(&mut ui, &frame, "Classic 6-Btn");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SelectControllerPreset(
            ControllerPreset::ClassicSixButton
        )]
    );
    click(&mut ui, &frame, "+");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetStickDeadzonePercent(16)]
    );
    click(&mut ui, &frame, "Controller rumble");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::SetRumbleEnabled(false)]
    );

    // Library Folders: Remove first user folder.
    click(&mut ui, &frame, "Remove");
    assert_eq!(
        home_frame_at(&mut ui, &snap, settings_vp).commands,
        [CouchCommand::RemoveLibraryFolder(std::path::PathBuf::from(
            "/Users/example/N64"
        ))]
    );

    // TV 720p (853.33x480 logical): measure UNCLIPPED visual bounding rects
    // (never .intersect(clip_rect), which masks real horizontal clipping!).
    let mut tv = CouchUi::new();
    tv.set_ui_scale_mode(UiScaleMode::Tv);
    tv.select_home_tab(HomeTab::Settings);
    let _ = home_frame_at(&mut tv, &snap, (1280, 720));
    let tv_frame = home_frame_at(&mut tv, &snap, (1280, 720));
    let expected_w = 1280.0f32 / 1.5;
    assert!(label(&tv_frame, "DISPLAY DEFAULTS").is_some());
    for clipped in &tv_frame.full_output.shapes {
        if let egui::Shape::Text(shape) = &clipped.shape {
            let unclipped = shape.visual_bounding_rect();
            if unclipped.is_positive() {
                assert!(
                    unclipped.left() >= -1.0
                        && unclipped.right() <= expected_w + 1.0
                        && unclipped.left() >= clipped.clip_rect.left() - 1.0
                        && unclipped.right() <= clipped.clip_rect.right() + 1.0,
                    "TV 853x480 Settings text {:?} clipped or escaped horizontally: unclipped={unclipped:?}, clip={:?}",
                    shape.galley.text(),
                    clipped.clip_rect
                );
            }
        }
    }
}

#[test]
fn layer3_enriched_catalog_metadata_displays_in_options_and_dock_not_poster_grid() {
    let enriched_games = [
        CouchGame {
            id: "alpenglow",
            title: "Alpenglow Grand Prix",
            raw_title: Some("ALPENGLOW_GP_U"),
            genre: Some("Racing"),
            year: Some(1998),
            developer: Some("Alpenglow Studio"),
            players: Some("1-4P"),
            summary: Some("Blistering anti-gravity alpine circuits for up to four players."),
            detail: Some("Recently played"),
            disambiguator: None,
            content_hash: "aa",
            native: NativeStatus::Ready,
            native_elapsed: None,
            recent: true,
            available: true,
            launch_route: LaunchRoute::CachedNative,
            favorite: true,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "legacy",
            title: "Legacy Classic",
            raw_title: None,
            genre: Some("Puzzle"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: None,
            disambiguator: None,
            content_hash: "bb",
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            recent: false,
            available: true,
            launch_route: LaunchRoute::Unknown,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
    ];
    let snap = CouchHomeSnapshot {
        games: &enriched_games,
        ..home()
    };

    let mut ui = CouchUi::new();
    let _ = home_frame_at(&mut ui, &snap, (1280, 760));
    let closed_frame = home_frame_at(&mut ui, &snap, (1280, 760));

    // Launch dock shows subtle year + players; developer & summary stay off the calm poster grid.
    assert!(label(&closed_frame, "1998").is_some());
    assert!(label(&closed_frame, "1-4P").is_some());
    assert!(label(&closed_frame, "Alpenglow Studio").is_none());
    assert!(
        label(
            &closed_frame,
            "Blistering anti-gravity alpine circuits for up to four players."
        )
        .is_none()
    );

    // Opening Game Options reveals year, players, developer, and summary cleanly.
    ui.set_home_options_open(true);
    let _ = home_frame_at(&mut ui, &snap, (1280, 760));
    let open_frame = home_frame_at(&mut ui, &snap, (1280, 760));
    assert!(label(&open_frame, "1998").is_some());
    assert!(label(&open_frame, "1-4P").is_some());
    assert!(label(&open_frame, "Alpenglow Studio").is_some());
    assert!(
        open_frame.full_output.shapes.iter().any(|c| matches!(
            &c.shape,
            egui::Shape::Text(shape) if shape.galley.text().contains("Blistering anti-gravity")
        )),
        "Game Options popover must display catalog summary"
    );

    // TV 720p (853x480 logical): Options popover stays strictly inside viewport bounds.
    let mut tv = CouchUi::new();
    tv.set_ui_scale_mode(UiScaleMode::Tv);
    tv.set_home_options_open(true);
    let _ = home_frame_at(&mut tv, &snap, (1280, 720));
    let tv_open = home_frame_at(&mut tv, &snap, (1280, 720));
    let expected_w = 1280.0f32 / 1.5;
    let expected_h = 720.0f32 / 1.5;
    for clipped in &tv_open.full_output.shapes {
        if let egui::Shape::Text(shape) = &clipped.shape {
            let visible = shape.visual_bounding_rect().intersect(clipped.clip_rect);
            if visible.is_positive() {
                assert!(
                    visible.left() >= -1.0
                        && visible.right() <= expected_w + 1.0
                        && visible.top() >= -1.0
                        && visible.bottom() <= expected_h + 1.0,
                    "Couch TV 853x480 Options popover text {:?} escaped viewport: {visible:?}",
                    shape.galley.text()
                );
            }
        }
    }
}

#[test]
fn multiplayer_1380_lobby_exception_pills_paste_auto_join_and_locate_rom() {
    use crate::couch::{OpenRoomItem, OpenRoomStatus};

    let rooms = [
        OpenRoomItem {
            code: "K7M9P2",
            game_title: "Hamlet Kart",
            host_name: "Maya",
            seated_count: 2,
            max_seats: 4,
            ping_ms: Some(18),
            region: Some("US-East"),
            library_match: true,
            rom_sha256: "1111",
            voice_enabled: true,
            cheats_enabled: false,
            in_match: false,
            status: OpenRoomStatus::Joinable,
            custom_cover: None,
        },
        OpenRoomItem {
            code: "C3D4E5",
            game_title: "Capture the Flag",
            host_name: "Riku",
            seated_count: 2,
            max_seats: 4,
            ping_ms: Some(42),
            region: Some("US-West"),
            library_match: true,
            rom_sha256: "2222",
            voice_enabled: true,
            cheats_enabled: true,
            in_match: false,
            status: OpenRoomStatus::Joinable,
            custom_cover: None,
        },
        OpenRoomItem {
            code: "N5V6W7",
            game_title: "Naval Combat Operations",
            host_name: "Kenji",
            seated_count: 2,
            max_seats: 4,
            ping_ms: Some(48),
            region: Some("US-West"),
            library_match: false,
            rom_sha256: "3333",
            voice_enabled: false,
            cheats_enabled: false,
            in_match: false,
            status: OpenRoomStatus::WrongVersion,
            custom_cover: None,
        },
        OpenRoomItem {
            code: "B7L8M9",
            game_title: "Blobby64",
            host_name: "Sora",
            seated_count: 1,
            max_seats: 4,
            ping_ms: Some(76),
            region: Some("EU-West"),
            library_match: false,
            rom_sha256: "4444",
            voice_enabled: false,
            cheats_enabled: false,
            in_match: false,
            status: OpenRoomStatus::RomRequired,
            custom_cover: None,
        },
        OpenRoomItem {
            code: "M2N3P4",
            game_title: "Baja Challenge",
            host_name: "Tessa",
            seated_count: 4,
            max_seats: 4,
            ping_ms: Some(21),
            region: Some("US-East"),
            library_match: true,
            rom_sha256: "5555",
            voice_enabled: true,
            cheats_enabled: false,
            in_match: true,
            status: OpenRoomStatus::InMatch,
            custom_cover: None,
        },
    ];

    let mut ui = multiplayer_tab();
    let snap = CouchHomeSnapshot {
        open_rooms: &rooms,
        relay_url: "wss://relay.fn64.app",
        relay_rtt_ms: Some(18),
        relay_region: Some("US-East"),
        ..home()
    };
    let frame = home_frame(&mut ui, &snap);

    // Exception-only pills present; zero room-code / Watch / Ready to Join clutter.
    for expected in [
        "All Rooms",
        "Matching ROMs",
        "Open Slots",
        "+  Create Room",
        "Hamlet Kart",
        "Host Cheats",
        "Wrong Version",
        "ROM Required",
        "In Match",
        "Locate ROM",
        "Relay 18 ms",
    ] {
        assert!(label(&frame, expected).is_some(), "missing {expected:?}");
    }
    for forbidden in ["K7M9P2", "M2N3P4", "Watch", "Ready to Join"] {
        assert!(
            label(&frame, forbidden).is_none(),
            "forbidden clutter {forbidden:?}"
        );
    }

    // Locate ROM is offered ONLY on RomRequired (NOT on WrongVersion), and emits LocateRomForRoom.
    assert_eq!(
        painted_text(&frame)
            .iter()
            .filter(|&&t| t == "Locate ROM")
            .count(),
        1,
        "WrongVersion must not offer Locate ROM"
    );
    click(&mut ui, &frame, "Locate ROM");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::LocateRomForRoom {
            code: "B7L8M9".into(),
            rom_sha256: "4444".into(),
        }]
    );

    // Ctrl/Cmd+V paste-anywhere auto-submits recognized invite links.
    let pasted_link = "https://fn64.app/join/K7M9P2#key=abc123";
    ui.push_event(egui::Event::Paste(pasted_link.to_owned()));
    let pasted_frame = home_frame(&mut ui, &snap);
    assert_eq!(
        pasted_frame.commands,
        [CouchCommand::JoinRoom {
            code: pasted_link.to_owned(),
        }]
    );
}

#[test]
fn multiplayer_1380_staging_v5_ready_toggle_voice_and_couch_853x480_bounds() {
    use crate::couch::{UiScaleMode, VoiceModeChoice, VoicePeerUi, VoiceState};

    let members = [
        RoomMember {
            id: 0,
            name: "Jeremy",
            seat: Some(1),
            game: MemberGame::Ready,
            ping_ms: None,
            me: true,
            host: true,
            chat_muted: false,
            ready: false,
            region: None,
        },
        RoomMember {
            id: 1,
            name: "Maya",
            seat: Some(2),
            game: MemberGame::Ready,
            ping_ms: Some(18),
            me: false,
            host: false,
            chat_muted: false,
            ready: true,
            region: Some("US-East"),
        },
        RoomMember {
            id: 2,
            name: "Devon",
            seat: Some(3),
            game: MemberGame::Ready,
            ping_ms: Some(24),
            me: false,
            host: false,
            chat_muted: false,
            ready: false,
            region: None,
        },
    ];
    let peers = [
        VoicePeerUi {
            member_id: 1,
            speaking: true,
            level_pct: 74,
            muted: false,
            volume_pct: 100,
        },
        VoicePeerUi {
            member_id: 2,
            speaking: false,
            level_pct: 0,
            muted: true,
            volume_pct: 80,
        },
    ];
    let voice = VoiceState {
        mode: VoiceModeChoice::PushToTalk,
        muted: false,
        deafened: false,
        ptt_active: false,
        local_speaking: false,
        local_level_pct: 62,
        input_device: Some("MacBook Pro Mic"),
        input_devices: &["MacBook Pro Mic"],
        status: None,
        peers: &peers,
    };
    let room = RoomInfo {
        code: "K7M9P2",
        is_host: true,
        game: Some("Hamlet Kart"),
        members: &members,
        phase: RoomPhase::Lobby,
        start_block: None,
        voice: Some(voice),
        ..RoomInfo::default()
    };
    let chat = [
        ChatLine {
            author: "",
            text: "Maya joined as P2",
            seat: None,
            received_at_unix_secs: 1_700_000_000,
        },
        ChatLine {
            author: "Maya",
            text: "Ready!",
            seat: Some(2),
            received_at_unix_secs: 1_700_000_060,
        },
    ];

    // 1. Compact 1280x760: single E2EE pill, Ready toggle, unified voice strip without Mute Self.
    let mut ui = multiplayer_tab();
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    let snap = CouchHomeSnapshot {
        room: Some(room),
        chat: &chat,
        glyph_set: InputGlyphSet::KeyboardMouse,
        ptt_key_label: Some("V"),
        ..home()
    };
    let mut first = ui.run_home((1280, 760), 1.0, &snap);
    first.full_output.textures_delta.clear();
    let mut desktop = ui.run_home((1280, 760), 1.0, &snap);
    desktop.full_output.textures_delta.clear();
    assert_eq!(
        painted_text(&desktop).iter().filter(|&&t| t == "E2EE").count(),
        1
    );
    assert!(label(&desktop, "Host Cheats: Off").is_some());
    assert!(label(&desktop, "Mute Self").is_none());
    assert!(label(&desktop, "Mute Mic").is_none());
    assert!(label(&desktop, "Muted").is_some());
    assert!(label(&desktop, "Push-to-Talk  V").is_some());
    assert!(label(&desktop, "Open Mic").is_some());
    assert!(label(&desktop, "Deafen").is_some());

    // Explicit Ready toggle emits SetReady(true).
    click(&mut ui, &desktop, "Ready Up");
    let mut ready_out = ui.run_home((1280, 760), 1.0, &snap);
    ready_out.full_output.textures_delta.clear();
    assert_eq!(ready_out.commands, [CouchCommand::SetReady(true)]);

    // 2. TV 1280x720 @ 1.5x (853x480 logical, narrow < 820pt) with Gamepad:
    //    voice mode selector (Muted / Push-to-Talk / Open Mic) remains visible & selectable!
    let mut tv = multiplayer_tab();
    tv.set_ui_scale_mode(UiScaleMode::Tv);
    let tv_snap = CouchHomeSnapshot {
        room: Some(room),
        chat: &chat,
        glyph_set: InputGlyphSet::StandardAbxy,
        ..home()
    };
    let mut tv_first = tv.run_home((1280, 720), 1.0, &tv_snap);
    tv_first.full_output.textures_delta.clear();
    let mut tv_frame = tv.run_home((1280, 720), 1.0, &tv_snap);
    tv_frame.full_output.textures_delta.clear();
    for expected in [
        "Hamlet Kart",
        "E2EE",
        "K7M9P2",
        "Leave Room",
        "Muted",
        "Push-to-Talk",
        "Open Mic",
        "Peer Options",
        "Copy Link",
        "Quick Chat",
        "Deafen",
    ] {
        let pos = label(&tv_frame, expected)
            .unwrap_or_else(|| panic!("TV 853x480 missing {expected:?}"));
        assert!(
            pos.x >= 0.0 && pos.x <= 854.0 && pos.y >= 0.0 && pos.y <= 481.0,
            "TV 853x480: {expected:?} at {pos:?} escaped logical viewport"
        );
    }
    // 3. TV 1280x720 @ 1.5x (853x480 logical, narrow < 820pt) with KeyboardMouse:
    //    desktop controls MUST remain visible (decoupled from viewport width) AND
    //    voice mode controls (Muted / Push-to-Talk / Open Mic) are truly selectable!
    let mut tv_kb = multiplayer_tab();
    tv_kb.set_ui_scale_mode(UiScaleMode::Tv);
    let mut tv_kb_first = tv_kb.run_home((1280, 720), 1.0, &snap);
    tv_kb_first.full_output.textures_delta.clear();
    let mut tv_kb_frame = tv_kb.run_home((1280, 720), 1.0, &snap);
    tv_kb_frame.full_output.textures_delta.clear();
    for desktop_control in [
        "Leave Room",
        "Change Game",
        "Host Cheats: Off",
        "Invite",
        "Send",
        "Muted",
        "Push-to-Talk",
        "Open Mic",
        "MacBook Pro Mic",
    ] {
        assert!(
            label(&tv_kb_frame, desktop_control).is_some(),
            "narrow KB/mouse staging at TV 1.5x hid desktop control {desktop_control:?}"
        );
    }
    click(&mut tv_kb, &tv_kb_frame, "Open Mic");
    let mut open_mic_out = tv_kb.run_home((1280, 720), 1.0, &snap);
    open_mic_out.full_output.textures_delta.clear();
    assert_eq!(
        open_mic_out.commands,
        [CouchCommand::SetVoiceMode(VoiceModeChoice::OpenMic)]
    );
    click_last(&mut tv_kb, &tv_kb_frame, "Muted");
    let mut muted_out = tv_kb.run_home((1280, 720), 1.0, &snap);
    muted_out.full_output.textures_delta.clear();
    assert_eq!(
        muted_out.commands,
        [
            CouchCommand::SetVoiceMode(VoiceModeChoice::Muted),
            CouchCommand::SetMuted(true),
        ]
    );

    // Pure gamepad TV staging: X opens Peer Options, RB sends Quick Chat without switching tabs.
    assert!(tv.handle_gamepad_nav(GamepadNavEvent::Options));
    let mut opt_frame = tv.run_home((1280, 720), 1.0, &tv_snap);
    opt_frame.full_output.textures_delta.clear();
    assert!(label(&opt_frame, "Mute Peer").is_some());
    assert!(tv.handle_gamepad_nav(GamepadNavEvent::NextTab));
    let mut qc_frame = tv.run_home((1280, 720), 1.0, &tv_snap);
    qc_frame.full_output.textures_delta.clear();
    assert_eq!(qc_frame.commands, [CouchCommand::SendChat("Ready!".into())]);
    assert_eq!(tv.home_tab(), HomeTab::Multiplayer);
}

#[test]
fn multiplayer_1380_ingame_playing_hud_click_through_paused_rail_and_standalone_note() {
    use crate::couch::{VoiceModeChoice, VoicePeerUi, VoiceState};

    let members = [
        RoomMember {
            id: 0,
            name: "Jeremy",
            seat: Some(1),
            game: MemberGame::Ready,
            ping_ms: None,
            me: true,
            host: true,
            chat_muted: false,
            ready: false,
            region: None,
        },
        RoomMember {
            id: 1,
            name: "Maya",
            seat: Some(2),
            game: MemberGame::Ready,
            ping_ms: Some(18),
            me: false,
            host: false,
            chat_muted: false,
            ready: false,
            region: None,
        },
    ];
    let peers = [VoicePeerUi {
        member_id: 1,
        speaking: true,
        level_pct: 80,
        muted: false,
        volume_pct: 100,
    }];
    let chat = [
        ChatLine {
            author: "Old",
            text: "expired message",
            seat: Some(3),
            received_at_unix_secs: 980,
        },
        ChatLine {
            author: "Devon",
            text: "Watch the ice turn on lap 2",
            seat: Some(3),
            received_at_unix_secs: 996,
        },
        ChatLine {
            author: "Maya",
            text: "Nice save!",
            seat: Some(2),
            received_at_unix_secs: 998,
        },
        ChatLine {
            author: "Jeremy",
            text: "One more race after this?",
            seat: Some(1),
            received_at_unix_secs: 1000,
        },
    ];
    let room = RoomInfo {
        code: "K7M9P2",
        is_host: true,
        game: Some("Hamlet Kart"),
        members: &members,
        phase: RoomPhase::Playing,
        link: Some(LinkQuality {
            delay_ms: 33,
            ping_ms: 18,
        }),
        stall_text: Some("Waiting for Devon (paused, timeout in 6.5s)"),
        voice: Some(VoiceState {
            mode: VoiceModeChoice::PushToTalk,
            peers: &peers,
            ..Default::default()
        }),
        ..RoomInfo::default()
    };
    let snap = GameSnapshot {
        game_title: Some("Hamlet Kart"),
        in_match: true,
        room: Some(room),
        chat: &chat,
        now_unix_secs: 1000,
        ..game()
    };

    // 1. Playing HUD (quick_drawer_open == false): shows speaker pill, stall pill, and 3 recent toasts;
    //    drops expired > 8s toast; zero focus stealing.
    let mut ui = CouchUi::new();
    let playing = game_frame_at(&mut ui, &snap, (1280, 760));
    assert!(label(&playing, "Maya").is_some());
    assert!(label(&playing, "18 ms").is_some());
    assert!(label(&playing, "Watch the ice turn on lap 2").is_some());
    assert!(label(&playing, "Nice save!").is_some());
    assert!(label(&playing, "One more race after this?").is_some());
    assert!(label(&playing, "expired message").is_none());
    assert!(label(&playing, "Waiting for Devon (paused, timeout in 6.5s)").is_some());
    assert!(!ui.wants_keyboard_input());
    assert!(!ui.ui_owns_input());

    // Clicking on a bottom-left chat toast does NOT claim focus (strictly interactable(false)).
    let toast_pos = label(&playing, "Nice save!").unwrap();
    ui.push_event(egui::Event::PointerMoved(toast_pos));
    ui.push_event(button(toast_pos, true));
    ui.push_event(button(toast_pos, false));
    let after_click = game_frame_at(&mut ui, &snap, (1280, 760));
    assert!(after_click.commands.is_empty());
    assert!(!ui.wants_keyboard_input());

    // 2. Paused Esc Rail: zero competing toasts, shows Online Room row + voice strip.
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let paused = game_frame_at(&mut ui, &snap, (1280, 760));
    assert!(label(&paused, "Watch the ice turn on lap 2").is_none());
    assert!(label(&paused, "Online Room").is_some());
    assert!(label(&paused, "K7M9P2").is_some());
    assert!(label(&paused, "Delay 33 ms").is_some());
    assert!(label(&paused, "Muted").is_some());
    assert!(label(&paused, "PTT").is_some());
    assert!(label(&paused, "Open").is_some());
    assert!(label(&paused, "Deafen").is_some());
    click(&mut ui, &paused, "Deafen");
    assert_eq!(
        game_frame_at(&mut ui, &snap, (1280, 760)).commands,
        [CouchCommand::SetDeafened(true)]
    );

    // 3. --standalone mode: calm 1-line note in Online Room instead of dead buttons.
    let mut standalone_ui = CouchUi::new();
    standalone_ui.open_online_room_subview();
    standalone_ui.drawer.quick_opened_at = None;
    let standalone_snap = GameSnapshot {
        room: None,
        standalone_mode: true,
        ..game()
    };
    let standalone_frame = game_frame_at(&mut standalone_ui, &standalone_snap, (1280, 760));
    assert!(
        label(&standalone_frame, "Open fn64 to host or join online rooms.").is_some()
    );
    assert!(label(&standalone_frame, "Copy Room Link").is_none());
}

#[test]
fn multiplayer_1380_quick_chat_unbound_key_digit_shortcuts_and_pointer_consume() {
    use crate::couch::{ControlsState, VoiceModeChoice, VoiceState};

    let members = [RoomMember {
        id: 0,
        name: "Jeremy",
        seat: Some(1),
        game: MemberGame::Ready,
        ping_ms: Some(12),
        me: true,
        host: true,
        chat_muted: false,
        ready: true,
        region: None,
    }];
    let room = RoomInfo {
        code: "K7M9P2",
        is_host: true,
        game: Some("Hamlet Kart"),
        members: &members,
        phase: RoomPhase::Playing,
        voice: Some(VoiceState {
            mode: VoiceModeChoice::PushToTalk,
            ..Default::default()
        }),
        ..RoomInfo::default()
    };
    let snap_with_key = GameSnapshot {
        game_title: Some("Hamlet Kart"),
        in_match: true,
        room: Some(room),
        controls: Some(ControlsState {
            ptt_key_label: "V",
            ..Default::default()
        }),
        quick_chat_key_label: Some("/"),
        ..game()
    };
    let snap_suppressed = GameSnapshot {
        controls: Some(ControlsState {
            ptt_key_label: "Off",
            ..Default::default()
        }),
        quick_chat_key_label: None,
        ..snap_with_key.clone()
    };

    // Legend shows real unbound key labels when present and omits them when suppressed.
    let mut legend_ui = CouchUi::new();
    legend_ui.set_quick_drawer_open(true);
    legend_ui.drawer.quick_opened_at = None;
    let with_labels = game_frame_at(&mut legend_ui, &snap_with_key, (1280, 760));
    assert!(label(&with_labels, "/ Quick Chat").is_some());
    assert!(label(&with_labels, "V Push-to-Talk").is_some());
    assert!(label(&with_labels, "T Quick Chat").is_none());

    let suppressed_labels = game_frame_at(&mut legend_ui, &snap_suppressed, (1280, 760));
    assert!(label(&suppressed_labels, "/ Quick Chat").is_none());
    assert!(label(&suppressed_labels, "T Quick Chat").is_none());
    assert!(label(&suppressed_labels, "V Push-to-Talk").is_none());
    assert!(label(&suppressed_labels, "Off Push-to-Talk").is_none());

    // B1 key gating: default KeyT (N64 D-Up), Shift+Slash, and suppressed (None) never open Quick Chat.
    let mut ui = CouchUi::new();
    let _ = game_frame_at(&mut ui, &snap_with_key, (1280, 760));
    #[cfg(feature = "winit")]
    {
        use winit::keyboard::KeyCode;
        assert!(!ui.try_open_quick_chat_key(KeyCode::KeyT, true, false, egui::Modifiers::NONE));
        assert!(!ui.quick_chat_open());

        assert!(!ui.try_open_quick_chat_key(
            KeyCode::Slash,
            true,
            false,
            egui::Modifiers::SHIFT
        ));
        assert!(!ui.quick_chat_open());

        // Bound/suppressed key (None) never opens Quick Chat.
        ui.set_quick_chat_key(None);
        assert!(!ui.try_open_quick_chat_key(KeyCode::Slash, true, false, egui::Modifiers::NONE));
        assert!(!ui.quick_chat_open());

        // Unbound Slash opens Quick Chat and marks ui_owns_input().
        ui.set_quick_chat_key(Some(KeyCode::Slash));
        assert!(ui.try_open_quick_chat_key(KeyCode::Slash, true, false, egui::Modifiers::NONE));
        assert!(ui.quick_chat_open());
        assert!(ui.ui_owns_input());
    }
    #[cfg(not(feature = "winit"))]
    {
        ui.quick_chat_open = true;
        ui.quick_chat_focus_next = true;
    }

    // Render Quick Chat composer, verify pointer clicks over the panel are consumed (no mouse-capture leak).
    let open_frame = game_frame_at(&mut ui, &snap_with_key, (1280, 760));
    let chip_pos = label(&open_frame, "2 One sec").expect("quick chat chip visible");
    assert!(
        ui.pointer_press_consumed_by_overlay(Some(chip_pos)),
        "clicking a Quick Chat chip must be consumed before game mouse capture"
    );
    assert!(
        !ui.pointer_press_consumed_by_overlay(Some(egui::pos2(900.0, 200.0))),
        "clicks outside the Quick Chat panel must not be falsely consumed"
    );

    // Cleanup #3: unmodified digit `2` with empty input sends phrase #2 cleanly (without typing `2`).
    ui.push_event(egui::Event::Key {
        key: egui::Key::Num2,
        physical_key: Some(egui::Key::Num2),
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    ui.push_event(egui::Event::Text("2".to_owned()));
    let digit_out = game_frame_at(&mut ui, &snap_with_key, (1280, 760));
    assert_eq!(digit_out.commands, [CouchCommand::SendChat("One sec".into())]);
    assert!(!ui.quick_chat_open());
    assert!(ui.quick_chat_input.is_empty());

    // When input is non-empty, pressing `2` types into the message instead of firing quick phrase.
    ui.quick_chat_open = true;
    ui.quick_chat_focus_next = true;
    let _ = game_frame_at(&mut ui, &snap_with_key, (1280, 760));
    ui.push_event(egui::Event::Text("lap ".to_owned()));
    let _ = game_frame_at(&mut ui, &snap_with_key, (1280, 760));
    ui.push_event(egui::Event::Text("2".to_owned()));
    let typing_out = game_frame_at(&mut ui, &snap_with_key, (1280, 760));
    assert!(typing_out.commands.is_empty());
    assert!(ui.quick_chat_open());
    assert_eq!(ui.quick_chat_input, "lap 2");

    // Clicking a Quick Chat chip sends the phrase and closes cleanly.
    let chip_pos2 = label(&typing_out, "1 Ready!").expect("chip 1 visible");
    assert!(ui.pointer_press_consumed_by_overlay(Some(chip_pos2)));
    ui.push_event(egui::Event::PointerMoved(chip_pos2));
    ui.push_event(button(chip_pos2, true));
    ui.push_event(button(chip_pos2, false));
    let chip_out = game_frame_at(&mut ui, &snap_with_key, (1280, 760));
    assert_eq!(chip_out.commands, [CouchCommand::SendChat("Ready!".into())]);
    assert!(!ui.quick_chat_open());
}

#[test]
fn multiplayer_1380_staging_ptt_label_and_lb_rb_gating() {
    use crate::couch::{VoiceModeChoice, VoiceState};

    let members = [RoomMember {
        id: 0,
        name: "Jeremy",
        seat: Some(1),
        game: MemberGame::Ready,
        ping_ms: Some(14),
        me: true,
        host: true,
        chat_muted: false,
        ready: true,
        region: None,
    }];
    let cheat_names = [String::from("Turbo Boost")];
    let room = RoomInfo {
        code: "K7M9P2",
        is_host: true,
        game: Some("Hamlet Kart"),
        members: &members,
        phase: RoomPhase::Lobby,
        host_cheats: Some(Ok(&cheat_names)),
        voice: Some(VoiceState {
            mode: VoiceModeChoice::PushToTalk,
            ..Default::default()
        }),
        ..RoomInfo::default()
    };

    // Custom PTT label renders honestly; None omits keycap instead of hard-coding "V".
    let mut ui = multiplayer_tab();
    let snap_f9 = CouchHomeSnapshot {
        room: Some(room),
        glyph_set: InputGlyphSet::KeyboardMouse,
        ptt_key_label: Some("F9"),
        ..home()
    };
    let f9_frame = home_frame(&mut ui, &snap_f9);
    assert!(label(&f9_frame, "Push-to-Talk  F9").is_some());
    assert!(label(&f9_frame, "Push-to-Talk  V").is_none());

    let snap_none = CouchHomeSnapshot {
        room: Some(room),
        glyph_set: InputGlyphSet::KeyboardMouse,
        ptt_key_label: None,
        ..home()
    };
    let none_frame = home_frame(&mut ui, &snap_none);
    assert!(label(&none_frame, "Push-to-Talk").is_some());
    assert!(label(&none_frame, "Push-to-Talk  V").is_none());

    // Cleanup #6: keyboard PageDown (from_gamepad=false) does NOT fire Quick Chat or leave tab.
    assert!(!ui.handle_nav_internal(GamepadNavEvent::NextTab, false));
    assert!(home_frame(&mut ui, &snap_none).commands.is_empty());
    assert_eq!(ui.home_tab(), HomeTab::Multiplayer);

    // Gamepad RB while typing in Room Chat does NOT fire Quick Chat.
    let chat_pos = label(&none_frame, "Message room...").expect("chat input visible");
    ui.push_event(egui::Event::PointerMoved(chat_pos));
    ui.push_event(button(chat_pos, true));
    ui.push_event(button(chat_pos, false));
    let _ = home_frame(&mut ui, &snap_none);
    assert!(ui.wants_keyboard_input());
    assert!(!ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
    assert!(home_frame(&mut ui, &snap_none).commands.is_empty());

    // Gamepad RB while a modal is open is trapped by the modal and NEVER fires Quick Chat.
    ui.release_focus();
    let modal_snap = CouchHomeSnapshot {
        join_modal_open: true,
        ..snap_none
    };
    let _ = home_frame(&mut ui, &modal_snap);
    let _ = ui.handle_gamepad_nav(GamepadNavEvent::NextTab);
    assert!(!ui.home.pending_send_quick_chat);
    assert!(home_frame(&mut ui, &modal_snap).commands.is_empty());
}

fn find_unclipped_text_rect(frame: &CouchFrame, needle: &str) -> Option<(egui::Rect, egui::Rect)> {
    frame.full_output.shapes.iter().find_map(|clipped| match &clipped.shape {
        egui::Shape::Text(shape) if shape.galley.text() == needle => {
            Some((shape.visual_bounding_rect(), clipped.clip_rect))
        }
        _ => None,
    })
}

fn assert_unclipped_horizontal_bounds(
    frame: &CouchFrame,
    logical_w: f32,
    context: &str,
) {
    for clipped in &frame.full_output.shapes {
        if let egui::Shape::Text(shape) = &clipped.shape {
            let unclipped = shape.visual_bounding_rect();
            if unclipped.is_positive() {
                assert!(
                    unclipped.left() >= -1.0
                        && unclipped.right() <= logical_w + 1.0
                        && unclipped.left() >= clipped.clip_rect.left() - 1.0
                        && unclipped.right() <= clipped.clip_rect.right() + 1.0,
                    "{context}: text {:?} clipped or escaped horizontally: unclipped={unclipped:?}, clip={:?}, logical_w={logical_w}",
                    shape.galley.text(),
                    clipped.clip_rect
                );
            }
        }
    }
}

fn assert_pinned_label_fully_visible(
    frame: &CouchFrame,
    needle: &str,
    logical_w: f32,
    logical_h: f32,
    context: &str,
) -> egui::Rect {
    let (unclipped, clip) = find_unclipped_text_rect(frame, needle)
        .unwrap_or_else(|| panic!("{context}: missing pinned label {needle:?}"));
    assert!(
        unclipped.left() >= -0.5
            && unclipped.right() <= logical_w + 0.5
            && unclipped.top() >= -0.5
            && unclipped.bottom() <= logical_h + 0.5,
        "{context}: pinned label {needle:?} escaped viewport ({logical_w}x{logical_h}): {unclipped:?}"
    );
    assert!(
        unclipped.left() >= clip.left() - 0.5
            && unclipped.right() <= clip.right() + 0.5
            && unclipped.top() >= clip.top() - 0.5
            && unclipped.bottom() <= clip.bottom() + 0.5,
        "{context}: pinned label {needle:?} clipped by {clip:?}: {unclipped:?}"
    );
    unclipped
}

#[test]
fn fn64_1410_multi_scale_settings_unclipped_bounds_and_920pt_threshold() {
    use crate::couch::model::{
        ControllerPreset, GameAspect, HomeSettingsUi, LatencyPresetChoice, ViewFilter,
    };

    let folders = ["/roms/n64", "/mnt/retro/classics"];
    let hs = HomeSettingsUi {
        aspect: GameAspect::FourThree,
        filter: ViewFilter::Clean,
        msaa: crate::MsaaMode::Off,
        volume_percent: 80,
        muted: false,
        mute_on_unfocus: false,
        latency_preset: LatencyPresetChoice::Safe,
        controller_preset: ControllerPreset::ModernDualStick,
        deadzone_percent: 15,
        rumble_enabled: true,
        default_roms_dir: "/profile/roms",
        library_folders: &folders,
        app_version: "0.1.0",
        engine_summary: "Native AOT",
    };
    let snap = CouchHomeSnapshot {
        home_settings: Some(hs),
        controller: Some("Pro Pad"),
        automatic_native: Some(true),
        play_while_building: Some(true),
        ..home()
    };

    for viewport in [(1280, 720), (1920, 1080), (2560, 1440)] {
        for mode in UiScaleMode::ALL {
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.select_home_tab(HomeTab::Settings);
            let _ = home_frame_at(&mut ui, &snap, viewport);
            let frame = home_frame_at(&mut ui, &snap, viewport);
            let logical_w = viewport.0 as f32 / mode.factor();
            let ctx = format!("Settings {viewport:?} @ {mode:?}");

            assert_unclipped_horizontal_bounds(&frame, logical_w, &ctx);

            // Non-overlap between the three scale-stop labels in the segmented control.
            let r_compact = find_unclipped_text_rect(&frame, "Compact (1x)")
                .unwrap_or_else(|| panic!("{ctx}: missing Compact (1x)"))
                .0;
            let r_couch = find_unclipped_text_rect(&frame, "Couch (1.25x)")
                .unwrap_or_else(|| panic!("{ctx}: missing Couch (1.25x)"))
                .0;
            let r_tv = find_unclipped_text_rect(&frame, "TV (1.5x)")
                .unwrap_or_else(|| panic!("{ctx}: missing TV (1.5x)"))
                .0;
            assert!(!r_compact.intersects(r_couch), "{ctx}: Compact overlaps Couch");
            assert!(!r_couch.intersects(r_tv), "{ctx}: Couch overlaps TV");

            // 920pt 2-column threshold check:
            // - 1280x720 @ Couch (1.25x) => 1024pt logical => avail_w ~946pt >= 920pt => 2 columns.
            // - 1280x720 @ TV (1.5x) => 853pt logical => avail_w ~795pt < 920pt => 1 column
            //   (so LIBRARY & ARTWORK stacks in column 1 below DISPLAY/AUDIO/CONTROLLERS).
            let display_rect = find_unclipped_text_rect(&frame, "DISPLAY DEFAULTS")
                .expect("DISPLAY DEFAULTS")
                .0;
            if viewport == (1280, 720) && mode == UiScaleMode::Tv {
                if let Some((library_rect, _)) =
                    find_unclipped_text_rect(&frame, "LIBRARY & ARTWORK")
                {
                    assert!(
                        (library_rect.left() - display_rect.left()).abs() < 4.0,
                        "{ctx}: expected single-column Settings below 920pt (display={display_rect:?}, library={library_rect:?})"
                    );
                }
            } else {
                let library_rect = find_unclipped_text_rect(&frame, "LIBRARY & ARTWORK")
                    .unwrap_or_else(|| panic!("{ctx}: missing right-column LIBRARY & ARTWORK"))
                    .0;
                assert!(
                    library_rect.left() > display_rect.right() + 40.0,
                    "{ctx}: expected 2-column Settings >= 920pt (display={display_rect:?}, library={library_rect:?})"
                );
            }
        }
    }
}

#[test]
fn fn64_1410_multi_scale_room_lobby_and_staging_unclipped_and_decoupled() {
    use crate::couch::{OpenRoomItem, OpenRoomStatus, VoiceModeChoice, VoicePeerUi, VoiceState};

    let open_rooms = [OpenRoomItem {
        code: "K7M9P2",
        game_title: "Hamlet Kart",
        host_name: "Maya",
        seated_count: 2,
        max_seats: 4,
        ping_ms: Some(18),
        region: Some("US-East"),
        library_match: true,
        rom_sha256: "1111",
        voice_enabled: true,
        cheats_enabled: false,
        in_match: false,
        status: OpenRoomStatus::Joinable,
        custom_cover: None,
    }];
    let lobby_snap = CouchHomeSnapshot {
        open_rooms: &open_rooms,
        relay_url: "wss://relay.fn64.app",
        relay_rtt_ms: Some(18),
        relay_region: Some("US-East"),
        glyph_set: InputGlyphSet::KeyboardMouse,
        ..home()
    };

    let members = [
        RoomMember {
            id: 0,
            name: "PlayerOne",
            seat: Some(1),
            game: MemberGame::Ready,
            ping_ms: None,
            me: true,
            host: true,
            chat_muted: false,
            ready: false,
            region: None,
        },
        RoomMember {
            id: 1,
            name: "Maya",
            seat: Some(2),
            game: MemberGame::Ready,
            ping_ms: Some(18),
            me: false,
            host: false,
            chat_muted: false,
            ready: true,
            region: Some("US-East"),
        },
    ];
    let peers = [VoicePeerUi {
        member_id: 1,
        speaking: false,
        level_pct: 0,
        muted: false,
        volume_pct: 100,
    }];
    let cheat_names = [String::from("Turbo Boost")];
    let room = RoomInfo {
        code: "K7M9P2",
        is_host: true,
        game: Some("Hamlet Kart"),
        members: &members,
        phase: RoomPhase::Lobby,
        host_cheats: Some(Ok(&cheat_names)),
        voice: Some(VoiceState {
            mode: VoiceModeChoice::PushToTalk,
            muted: false,
            deafened: false,
            ptt_active: false,
            local_speaking: false,
            local_level_pct: 40,
            input_device: Some("Studio Mic"),
            input_devices: &["Studio Mic"],
            status: None,
            peers: &peers,
        }),
        ..RoomInfo::default()
    };
    let chat = [ChatLine {
        author: "Maya",
        text: "Ready!",
        seat: Some(2),
        received_at_unix_secs: 1_700_000_000,
    }];

    for viewport in [(1280, 720), (1920, 1080), (2560, 1440)] {
        for mode in UiScaleMode::ALL {
            let logical_w = viewport.0 as f32 / mode.factor();

            // Online Lobby unclipped bounds across all 9 combos.
            let mut lobby_ui = multiplayer_tab();
            lobby_ui.set_ui_scale_mode(mode);
            let _ = home_frame_at(&mut lobby_ui, &lobby_snap, viewport);
            let lobby_frame = home_frame_at(&mut lobby_ui, &lobby_snap, viewport);
            assert_unclipped_horizontal_bounds(
                &lobby_frame,
                logical_w,
                &format!("Lobby {viewport:?} @ {mode:?}"),
            );

            // Room Staging in BOTH KeyboardMouse and StandardAbxy across all 9 combos.
            for glyph_set in [InputGlyphSet::KeyboardMouse, InputGlyphSet::StandardAbxy] {
                let snap = CouchHomeSnapshot {
                    room: Some(room),
                    chat: &chat,
                    glyph_set,
                    ptt_key_label: Some("V"),
                    ..home()
                };
                let mut ui = multiplayer_tab();
                ui.set_ui_scale_mode(mode);
                let _ = home_frame_at(&mut ui, &snap, viewport);
                let frame = home_frame_at(&mut ui, &snap, viewport);
                let ctx = format!("Room {viewport:?} @ {mode:?} ({glyph_set:?})");
                assert_unclipped_horizontal_bounds(&frame, logical_w, &ctx);

                // Voice mode controls ALWAYS visible & non-overlapping in every mode.
                let r_muted = find_unclipped_text_rect(&frame, "Muted")
                    .unwrap_or_else(|| panic!("{ctx}: missing Muted"))
                    .0;
                let r_open = find_unclipped_text_rect(&frame, "Open Mic")
                    .unwrap_or_else(|| panic!("{ctx}: missing Open Mic"))
                    .0;
                assert!(!r_muted.intersects(r_open), "{ctx}: Muted overlaps Open Mic");

                // Host secondary controls (Change Game + Host Cheats) stay visible & unclipped
                // for BOTH keyboard/mouse and controller hosts at every resolution & scale.
                for host_ctrl in ["Change Game", "Host Cheats: Off"] {
                    let (rect, clip) = find_unclipped_text_rect(&frame, host_ctrl)
                        .unwrap_or_else(|| panic!("{ctx}: missing host control {host_ctrl:?}"));
                    assert!(
                        rect.left() >= clip.left() - 1.0 && rect.right() <= clip.right() + 1.0,
                        "{ctx}: host control {host_ctrl:?} clipped horizontally: {rect:?} vs {clip:?}"
                    );
                }

                if !glyph_set.is_gamepad() {
                    for ctrl in ["Leave Room", "Invite", "Send"] {
                        assert!(
                            label(&frame, ctrl).is_some(),
                            "{ctx}: KB/mouse missing {ctrl:?}"
                        );
                    }
                }
            }
        }
    }

    // Regression (R1 B1): controller-only host navigates with D-pad + A to Host Cheats
    // and emits CouchCommand::SetHostCheats(true) at both 1280x720 TV (1.5x) and 1920x1080 Couch (1.25x).
    for (viewport, mode) in [((1280, 720), UiScaleMode::Tv), ((1920, 1080), UiScaleMode::Couch)] {
        let gp_snap = CouchHomeSnapshot {
            room: Some(room),
            chat: &chat,
            glyph_set: InputGlyphSet::StandardAbxy,
            ..home()
        };
        let mut gp_ui = multiplayer_tab();
        gp_ui.set_ui_scale_mode(mode);
        let _ = home_frame_at(&mut gp_ui, &gp_snap, viewport);
        let initial = home_frame_at(&mut gp_ui, &gp_snap, viewport);
        let cheats_rect = find_unclipped_text_rect(&initial, "Host Cheats: Off")
            .unwrap_or_else(|| panic!("{viewport:?} @ {mode:?}: missing Host Cheats: Off"))
            .0;
        assert!(
            find_unclipped_text_rect(&initial, "Change Game").is_some(),
            "{viewport:?} @ {mode:?}: controller host missing Change Game"
        );

        let mut activated_cheats = false;
        let try_activate_if_cheats = |gp_ui: &mut CouchUi| -> bool {
            if let Some(focused_id) = gp_ui.context().memory(|m| m.focused()) {
                if let Some(resp) = gp_ui.context().read_response(focused_id) {
                    if resp.rect.contains(cheats_rect.center()) {
                        assert!(gp_ui.handle_gamepad_nav(GamepadNavEvent::Activate));
                        let out = home_frame_at(gp_ui, &gp_snap, viewport);
                        assert_eq!(
                            out.commands,
                            [CouchCommand::SetHostCheats(true)],
                            "{viewport:?} @ {mode:?}: D-pad + A on Host Cheats must emit SetHostCheats(true)"
                        );
                        return true;
                    }
                }
            }
            false
        };
        'search: for _ in 0..24 {
            assert!(gp_ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let _ = home_frame_at(&mut gp_ui, &gp_snap, viewport);
            if try_activate_if_cheats(&mut gp_ui) {
                activated_cheats = true;
                break 'search;
            }
            // Host Cheats sits horizontally beside Change Game on the left footer row:
            // probe Right when on the same vertical band as Host Cheats.
            let on_cheats_row = gp_ui
                .context()
                .memory(|m| m.focused())
                .and_then(|fid| gp_ui.context().read_response(fid))
                .is_some_and(|r| (r.rect.center().y - cheats_rect.center().y).abs() < 16.0);
            if on_cheats_row {
                assert!(gp_ui.handle_gamepad_nav(GamepadNavEvent::Right));
                let _ = home_frame_at(&mut gp_ui, &gp_snap, viewport);
                if try_activate_if_cheats(&mut gp_ui) {
                    activated_cheats = true;
                    break 'search;
                }
            }
        }
        assert!(
            activated_cheats,
            "{viewport:?} @ {mode:?}: D-pad navigation never reached Host Cheats control"
        );
    }

    // Online Lobby top action bar wraps cleanly below 720pt (e.g. 960x720 @ TV 1.5x -> 640pt).
    let mut narrow_lobby = multiplayer_tab();
    narrow_lobby.set_ui_scale_mode(UiScaleMode::Tv);
    let _ = home_frame_at(&mut narrow_lobby, &lobby_snap, (960, 720));
    let narrow_frame = home_frame_at(&mut narrow_lobby, &lobby_snap, (960, 720));
    let narrow_w = 960.0 / 1.5;
    assert_unclipped_horizontal_bounds(&narrow_frame, narrow_w, "Lobby wrapped < 720pt");
    let all_rooms = find_unclipped_text_rect(&narrow_frame, "All Rooms")
        .expect("All Rooms")
        .0;
    let join_btn = find_unclipped_text_rect(&narrow_frame, "Join")
        .expect("Join")
        .0;
    assert!(
        join_btn.top() > all_rooms.bottom(),
        "Online Lobby inline join bar must wrap onto second row below 720pt: all={all_rooms:?}, join={join_btn:?}"
    );
}

#[test]
fn fn64_1410_multi_scale_pinned_modal_footers_and_esc_rail_breathing_room() {
    use crate::couch::profile_picker::{Accent, BuiltInAvatar, ProfileAvatar, UserProfile};
    use crate::couch::{GameAudio, OpenRoomItem, OpenRoomStatus};

    let many_rooms = [
        OpenRoomItem {
            code: "AA11BB",
            game_title: "Hamlet Kart",
            host_name: "Maya",
            seated_count: 2,
            max_seats: 4,
            ping_ms: Some(18),
            region: Some("US-East"),
            library_match: true,
            status: OpenRoomStatus::Joinable,
            ..Default::default()
        },
        OpenRoomItem {
            code: "CC22DD",
            game_title: "Baja Challenge",
            host_name: "Riku",
            seated_count: 3,
            max_seats: 4,
            ping_ms: Some(32),
            region: Some("US-West"),
            library_match: true,
            status: OpenRoomStatus::Joinable,
            ..Default::default()
        },
        OpenRoomItem {
            code: "EE33FF",
            game_title: "Blocks Flash",
            host_name: "Kenji",
            seated_count: 1,
            max_seats: 4,
            ping_ms: Some(44),
            region: Some("EU-West"),
            library_match: false,
            status: OpenRoomStatus::RomRequired,
            ..Default::default()
        },
        OpenRoomItem {
            code: "GG44HH",
            game_title: "Blobby64",
            host_name: "Sora",
            seated_count: 2,
            max_seats: 4,
            ping_ms: Some(55),
            region: Some("US-East"),
            library_match: true,
            status: OpenRoomStatus::Joinable,
            ..Default::default()
        },
        OpenRoomItem {
            code: "JJ55KK",
            game_title: "Capture the Flag",
            host_name: "Tessa",
            seated_count: 2,
            max_seats: 4,
            ping_ms: Some(29),
            region: Some("US-East"),
            library_match: true,
            status: OpenRoomStatus::Joinable,
            ..Default::default()
        },
    ];
    let profiles = [
        UserProfile {
            id: "default".into(),
            name: "River".into(),
            avatar: ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::ControllerPort,
            },
            accent: Accent::Gold,
            created_at_epoch_s: 1,
        },
        UserProfile {
            id: "p2".into(),
            name: "Sky".into(),
            avatar: ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::Cat,
            },
            accent: Accent::Cyan,
            created_at_epoch_s: 2,
        },
    ];

    for viewport in [(1280, 720), (1920, 1080), (2560, 1440)] {
        for mode in UiScaleMode::ALL {
            let logical_w = viewport.0 as f32 / mode.factor();
            let logical_h = viewport.1 as f32 / mode.factor();

            // 1. Join Room modal: Cancel + Watch as Spectator + Join Room stay pinned on-screen.
            let join_snap = CouchHomeSnapshot {
                join_modal_open: true,
                open_rooms: &many_rooms,
                ..home()
            };
            let mut join_ui = CouchUi::new();
            join_ui.set_ui_scale_mode(mode);
            let _ = home_frame_at(&mut join_ui, &join_snap, viewport);
            let join_frame = home_frame_at(&mut join_ui, &join_snap, viewport);
            let join_ctx = format!("JoinModal {viewport:?} @ {mode:?}");
            let r_cancel =
                assert_pinned_label_fully_visible(&join_frame, "Cancel", logical_w, logical_h, &join_ctx);
            let r_join = assert_pinned_label_fully_visible(
                &join_frame,
                "Join Room",
                logical_w,
                logical_h,
                &join_ctx,
            );
            assert!(!r_cancel.intersects(r_join), "{join_ctx}: Cancel overlaps Join Room");

            // 2. Profile Picker modal: Cancel + Save Profile stay pinned on-screen.
            let prof_snap = CouchHomeSnapshot {
                profiles: &profiles,
                active_player: Some("default"),
                ..home()
            };
            let mut prof_ui = CouchUi::new();
            prof_ui.set_ui_scale_mode(mode);
            prof_ui.profile = Some(crate::couch::profile_picker::ProfilePickerState::default());
            let _ = home_frame_at(&mut prof_ui, &prof_snap, viewport);
            let prof_frame = home_frame_at(&mut prof_ui, &prof_snap, viewport);
            let prof_ctx = format!("ProfileModal {viewport:?} @ {mode:?}");
            let p_cancel = assert_pinned_label_fully_visible(
                &prof_frame,
                "Cancel",
                logical_w,
                logical_h,
                &prof_ctx,
            );
            let p_save = assert_pinned_label_fully_visible(
                &prof_frame,
                "Save Profile",
                logical_w,
                logical_h,
                &prof_ctx,
            );
            assert!(!p_cancel.intersects(p_save), "{prof_ctx}: Cancel overlaps Save Profile");

            // 3. In-game Esc Command Rail Root: Quit to Library + legend stay unclipped with >= 10pt bottom breathing room.
            let mut rail_ui = CouchUi::new();
            rail_ui.set_ui_scale_mode(mode);
            rail_ui.set_quick_drawer_open(true);
            rail_ui.drawer.quick_opened_at = None;
            let rail_snap = GameSnapshot {
                game_title: Some("Hamlet Kart"),
                engine: EngineMode::LocalNativeAot,
                native: NativeStatus::Ready,
                fps: Some(60.0),
                glyph_set: InputGlyphSet::StandardAbxy,
                game_audio: Some(GameAudio {
                    volume_percent: 80,
                    muted: false,
                }),
                ..game()
            };
            let _ = game_frame_at(&mut rail_ui, &rail_snap, viewport);
            let rail_frame = game_frame_at(&mut rail_ui, &rail_snap, viewport);
            let rail_ctx = format!("EscRail {viewport:?} @ {mode:?}");
            let quit_rect = assert_pinned_label_fully_visible(
                &rail_frame,
                "Quit to Library",
                logical_w,
                logical_h,
                &rail_ctx,
            );
            let legend_rect = assert_pinned_label_fully_visible(
                &rail_frame,
                "A Select",
                logical_w,
                logical_h,
                &rail_ctx,
            );
            assert!(
                legend_rect.top() > quit_rect.bottom(),
                "{rail_ctx}: legend overlaps Quit to Library"
            );
            assert!(
                logical_h - legend_rect.bottom() >= 10.0,
                "{rail_ctx}: bottom breathing room < 10pt (bottom={}, logical_h={logical_h})",
                legend_rect.bottom()
            );

            // 4. Esc Command Rail in an active Online Room at 1280x720 TV (1.5x):
            //    all 4 voice strip buttons (Muted / PTT / Open / Deafen) stay strictly
            //    unclipped above the pinned footer line.
            if viewport == (1280, 720) && mode == UiScaleMode::Tv {
                let mut room_rail_ui = CouchUi::new();
                room_rail_ui.set_ui_scale_mode(mode);
                room_rail_ui.set_quick_drawer_open(true);
                room_rail_ui.drawer.quick_opened_at = None;
                let room_rail_snap = GameSnapshot {
                    game_title: Some("Hamlet Kart"),
                    engine: EngineMode::LocalNativeAot,
                    native: NativeStatus::Ready,
                    fps: Some(60.0),
                    in_match: true,
                    glyph_set: InputGlyphSet::StandardAbxy,
                    game_audio: Some(GameAudio {
                        volume_percent: 80,
                        muted: false,
                    }),
                    room: Some(RoomInfo {
                        code: "K7M9P2",
                        is_host: true,
                        game: Some("Hamlet Kart"),
                        phase: RoomPhase::Playing,
                        voice: Some(crate::couch::VoiceState {
                            mode: crate::couch::VoiceModeChoice::PushToTalk,
                            ..Default::default()
                        }),
                        ..RoomInfo::default()
                    }),
                    ..game()
                };
                let _ = game_frame_at(&mut room_rail_ui, &room_rail_snap, viewport);
                let room_rail_frame = game_frame_at(&mut room_rail_ui, &room_rail_snap, viewport);
                let room_ctx = "EscRail(InRoom) (1280, 720) @ Tv";
                let end_rect = assert_pinned_label_fully_visible(
                    &room_rail_frame,
                    "End Match",
                    logical_w,
                    logical_h,
                    room_ctx,
                );
                for voice_label in ["Muted", "PTT", "Open", "Deafen"] {
                    let vrect = assert_pinned_label_fully_visible(
                        &room_rail_frame,
                        voice_label,
                        logical_w,
                        logical_h,
                        room_ctx,
                    );
                    assert!(
                        vrect.bottom() < end_rect.top(),
                        "{room_ctx}: voice button {voice_label:?} ({vrect:?}) overlaps or sits behind footer ({end_rect:?})"
                    );
                }
            }
        }
    }
}

/// Find the UNCLIPPED visual bounding rect of the first painted text shape
/// matching `needle` exactly (never intersects with `clip_rect`).
fn unclipped_text_rect(frame: &CouchFrame, needle: &str) -> Option<Rect> {
    fn walk(shape: &egui::Shape, needle: &str) -> Option<Rect> {
        match shape {
            egui::Shape::Text(s) if s.galley.text() == needle => Some(s.visual_bounding_rect()),
            egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
            _ => None,
        }
    }
    frame
        .full_output
        .shapes
        .iter()
        .find_map(|clipped| walk(&clipped.shape, needle))
}

/// Count painted text shapes matching `needle` exactly.
fn count_exact_labels(frame: &CouchFrame, needle: &str) -> usize {
    fn walk(shape: &egui::Shape, needle: &str) -> usize {
        match shape {
            egui::Shape::Text(s) if s.galley.text() == needle => 1,
            egui::Shape::Vec(v) => v.iter().map(|s| walk(s, needle)).sum(),
            _ => 0,
        }
    }
    frame
        .full_output
        .shapes
        .iter()
        .map(|clipped| walk(&clipped.shape, needle))
        .sum()
}

#[test]
fn options_popover_esc_blurs_typing_first_save_stays_open_and_anchors_above_dock() {
    let mut ui = CouchUi::new();
    let snap = home();

    let base = home_frame(&mut ui, &snap);
    let play_rect = unclipped_text_rect(&base, "Play").expect("Launch Dock Play button");
    click(&mut ui, &base, "Options");
    let open = home_frame(&mut ui, &snap);
    assert!(ui.home.options_open, "Options popover must open on click");
    assert!(
        ui.home
            .focus
            .zones()
            .iter()
            .any(|z| z.id() == FocusZoneId::HOME_OPTIONS),
        "Options popover must register FocusZoneId::HOME_OPTIONS"
    );

    // Verify grouped menu rows and unclipped anchoring strictly above the Launch Dock Play CTA.
    for row in ["Play Online", "Add to Favorites", "Manage Saves & Cheats"] {
        let r = unclipped_text_rect(&open, row)
            .unwrap_or_else(|| panic!("expected popover row {row:?}"));
        assert!(
            r.bottom() < play_rect.top(),
            "popover row {row:?} ({r:?}) must anchor cleanly above Launch Dock Play ({play_rect:?})"
        );
    }

    // Focus the Display Title input, edit it, and verify Save commits WITHOUT closing popover.
    let title_label_rect = unclipped_text_rect(&open, "Display title").expect("Display title");
    let input_pos = Pos2::new(title_label_rect.left() + 40.0, title_label_rect.bottom() + 18.0);
    ui.push_event(egui::Event::PointerMoved(input_pos));
    ui.push_event(button(input_pos, true));
    ui.push_event(button(input_pos, false));
    let _ = home_frame(&mut ui, &snap);
    assert!(ui.wants_keyboard_input(), "Display title input must hold focus");
    ui.push_event(egui::Event::Text(" X".into()));
    let editing = home_frame(&mut ui, &snap);

    // First Esc (via GamepadNavEvent::Back, which desktop Esc maps to) blurs typing ONLY.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    let blurred = home_frame(&mut ui, &snap);
    assert!(
        ui.home.options_open,
        "first Esc while typing must blur the input without closing the Options popover"
    );
    assert!(
        !ui.wants_keyboard_input(),
        "first Esc must release keyboard focus from the text input"
    );

    // Clicking Save commits the title and keeps the Options popover open.
    click(&mut ui, &blurred, "Save");
    let saved = home_frame(&mut ui, &snap);
    assert!(
        saved.commands.iter().any(|c| matches!(
            c,
            CouchCommand::SetGameTitle { id, title }
                if id == "a" && title.as_deref().is_some_and(|t| t.contains(" X"))
        )),
        "Save must emit SetGameTitle, got {:?}",
        saved.commands
    );
    assert!(
        ui.home.options_open,
        "clicking Save must NOT close the Options popover"
    );

    // Second Esc (with no text field focused) closes the popover.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    let _ = home_frame(&mut ui, &snap);
    assert!(
        !ui.home.options_open,
        "second Esc after blur must close the Options popover"
    );
    let _ = editing;
}

#[test]
fn create_room_relay_url_commits_only_when_valid_with_inline_error_below_input() {
    let mut ui = CouchUi::new();
    let snap = home();
    ui.select_home_tab(HomeTab::Multiplayer);
    let mp = home_frame(&mut ui, &snap);
    click(&mut ui, &mp, "+  Create Room");
    let form = home_frame(&mut ui, &snap);

    // Expand Custom Relay (Advanced) disclosure.
    click(&mut ui, &form, "Custom Relay (Advanced)");
    let expanded = home_frame(&mut ui, &snap);
    let relay_label = unclipped_text_rect(&expanded, "Relay URL").expect("Relay URL label");

    // Typing an invalid relay URL must NOT emit SetRelayUrl and must show an inline error
    // strictly below the input rect (unclipped).
    ui.home.relay_url = "not-a-relay".to_owned();
    let invalid_frame = home_frame(&mut ui, &snap);
    assert!(
        !invalid_frame
            .commands
            .iter()
            .any(|c| matches!(c, CouchCommand::SetRelayUrl(_))),
        "invalid relay URL must never emit SetRelayUrl: {:?}",
        invalid_frame.commands
    );
    let err_rect = unclipped_text_rect(
        &invalid_frame,
        "Must start with wss:// (or ws:// for localhost)",
    )
    .expect("inline relay validation error");
    assert!(
        err_rect.top() > relay_label.bottom() + 28.0,
        "inline error ({err_rect:?}) must sit directly beneath the relay input below {relay_label:?}"
    );

    // Typing a valid relay URL into the input must NOT emit SetRelayUrl on keystroke,
    // and MUST emit once on Enter.
    ui.home.relay_url = "wss://relay.example.com".to_owned();
    let typed = home_frame(&mut ui, &snap);
    assert!(
        !typed
            .commands
            .iter()
            .any(|c| matches!(c, CouchCommand::SetRelayUrl(_))),
        "valid relay URL must not emit SetRelayUrl before Enter/blur"
    );
    assert!(
        unclipped_text_rect(
            &typed,
            "Must start with wss:// (or ws:// for localhost)"
        )
        .is_none(),
        "valid relay URL must clear the inline error"
    );

    // Focus input directly via its rendered text rect and press Enter -> commits SetRelayUrl once.
    let input_pos = unclipped_text_rect(&typed, "wss://relay.example.com")
        .expect("relay URL text inside input")
        .center();
    ui.push_event(egui::Event::PointerMoved(input_pos));
    ui.push_event(button(input_pos, true));
    ui.push_event(button(input_pos, false));
    let _ = home_frame(&mut ui, &snap);
    ui.push_event(egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let committed = home_frame(&mut ui, &snap);
    assert_eq!(
        committed
            .commands
            .iter()
            .filter(|c| matches!(c, CouchCommand::SetRelayUrl(u) if u == "wss://relay.example.com"))
            .count(),
        1,
        "pressing Enter on a valid relay URL must commit SetRelayUrl once, got {:?}",
        committed.commands
    );
}

#[test]
fn online_lobby_inline_join_validates_with_parse_preview_and_highlights_cta() {
    let mut ui = CouchUi::new();
    let snap = home();
    ui.select_home_tab(HomeTab::Multiplayer);

    // Invalid invite text shows inline parse_preview error and does not highlight Join to CTA_BG.
    ui.home.join_code = "not-valid-code!!".to_owned();
    let invalid = home_frame(&mut ui, &snap);
    let join_rect = unclipped_text_rect(&invalid, "Join").expect("inline Join CTA");
    let err_rect = unclipped_text_rect(
        &invalid,
        "Enter a 6-character room code or paste a valid fn64 invite link.",
    )
    .expect("inline Join parse_preview error");
    assert!(
        err_rect.top() > join_rect.bottom(),
        "inline Join error ({err_rect:?}) must appear cleanly below the Join bar ({join_rect:?})"
    );
    let join_has_cta_bg = |frame: &CouchFrame, text_rect: Rect| {
        frame.full_output.shapes.iter().any(|c| match &c.shape {
            egui::Shape::Rect(r) => {
                r.fill == crate::couch::theme::CTA_BG && r.rect.contains(text_rect.center())
            }
            _ => false,
        })
    };
    assert!(
        !join_has_cta_bg(&invalid, join_rect),
        "disabled inline Join must not use CTA_BG ivory highlight"
    );

    // Valid 6-char room code clears the error, highlights Join to CTA_BG, and joins on click.
    ui.home.join_code = "ABC234".to_owned();
    let valid = home_frame(&mut ui, &snap);
    let valid_join_rect = unclipped_text_rect(&valid, "Join").expect("valid inline Join CTA");
    assert!(
        unclipped_text_rect(
            &valid,
            "Enter a 6-character room code or paste a valid fn64 invite link."
        )
        .is_none(),
        "valid 6-char code must clear the inline Join error"
    );
    assert!(
        join_has_cta_bg(&valid, valid_join_rect),
        "valid inline Join CTA must highlight to CTA_BG ivory"
    );
    click(&mut ui, &valid, "Join");
    let joined = home_frame(&mut ui, &snap);
    assert!(
        joined.commands.iter().any(|c| matches!(
            c,
            CouchCommand::JoinRoom { code, .. } if code == "ABC234"
        )),
        "clicking valid inline Join must emit JoinRoom(ABC234), got {:?}",
        joined.commands
    );
}

#[test]
fn quick_room_registers_focus_zone_and_solo_screen_crop_stays_unclipped() {
    for mode in [UiScaleMode::Couch, UiScaleMode::Tv] {
        let mut ui = CouchUi::new();
        ui.set_ui_scale_mode(mode);
        ui.set_quick_drawer_open(true);
        ui.drawer.quick_opened_at = None;
        let snap = GameSnapshot {
            in_match: true,
            visuals: crate::couch::VisualsState {
                solo_screen_crop: crate::settings::SoloScreenCrop::QuadP1,
                ..crate::couch::VisualsState::default()
            },
            room: Some(RoomInfo {
                code: "K7M9P2",
                is_host: true,
                game: Some("Hamlet Kart"),
                phase: RoomPhase::Playing,
                ..RoomInfo::default()
            }),
            ..game()
        };
        let root = game_frame_at(&mut ui, &snap, (1280, 720));
        click(&mut ui, &root, "Online Room");
        let room_frame = game_frame_at(&mut ui, &snap, (1280, 720));

        assert!(
            ui.focus
                .zones()
                .iter()
                .any(|z| z.id() == FocusZoneId::QUICK_ROOM),
            "{mode:?}: Online Room subview must register FocusZoneId::QUICK_ROOM"
        );
        let title_rect =
            unclipped_text_rect(&room_frame, "Solo Screen Crop").expect("Solo Screen Crop label");
        let logical_w = 1280.0 / mode.factor();
        let logical_h = 720.0 / mode.factor();
        assert!(
            title_rect.left() >= 0.0
                && title_rect.right() <= logical_w
                && title_rect.top() >= 0.0
                && title_rect.bottom() <= logical_h,
            "{mode:?}: Solo Screen Crop ({title_rect:?}) clipped outside {logical_w}x{logical_h}"
        );
    }
}

#[test]
fn more_display_omits_duplicate_primary_controls_and_audio_mute_is_amber() {
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let snap = GameSnapshot {
        game_title: Some("Hamlet Kart"),
        game_audio: Some(crate::couch::GameAudio {
            volume_percent: 65,
            muted: true,
        }),
        ..game()
    };

    // Open Display subview and expand "More Display, Textures & Engine" in a tall viewport
    // so every section of the expanded disclosure is rendered and measurable.
    let root = game_frame_at(&mut ui, &snap, (1600, 1600));
    click(&mut ui, &root, "Display");
    let display = game_frame_at(&mut ui, &snap, (1600, 1600));
    click(&mut ui, &display, "More Display, Textures & Engine");
    let expanded = game_frame_at(&mut ui, &snap, (1600, 1600));

    // Primary Display controls appear once on the rail and are NOT duplicated inside More Display.
    assert_eq!(
        count_exact_labels(&expanded, "CRT Filter"),
        1,
        "CRT Filter must appear exactly once on the primary Display rail"
    );
    for omitted in [
        "LOOK PRESET",
        "INTERNAL RESOLUTION",
        "True Widescreen",
        "Studio Monitor CRT",
    ] {
        assert_eq!(
            count_exact_labels(&expanded, omitted),
            0,
            "More Display must not duplicate primary control {omitted:?}"
        );
    }
    // Advanced controls MUST still be present in More Display.
    for advanced in ["CORE HD CLARITY", "Remaster Lighting", "2D HUD & SPRITES"] {
        assert!(
            unclipped_text_rect(&expanded, advanced).is_some(),
            "expected advanced enhancement section {advanced:?} in More Display"
        );
    }

    // Open Audio subview and verify Mute Game Audio uses amber (BUILDING) active tint, never green READY.
    let mut audio_ui = CouchUi::new();
    audio_ui.set_quick_drawer_open(true);
    audio_ui.drawer.quick_opened_at = None;
    let root2 = game_frame(&mut audio_ui, &snap);
    click(&mut audio_ui, &root2, "Audio");
    let audio = game_frame(&mut audio_ui, &snap);
    let mute_rect = unclipped_text_rect(&audio, "Mute Game Audio").expect("Mute Game Audio");
    let row_band = Rect::from_min_max(
        Pos2::new(mute_rect.left() - 20.0, mute_rect.top() - 16.0),
        Pos2::new(mute_rect.right() + 300.0, mute_rect.bottom() + 16.0),
    );
    let has_green_pill = audio.full_output.shapes.iter().any(|c| match &c.shape {
        egui::Shape::Rect(r) => r.fill == crate::couch::READY && r.rect.intersects(row_band),
        _ => false,
    });
    let has_amber_pill = audio.full_output.shapes.iter().any(|c| match &c.shape {
        egui::Shape::Rect(r) => r.fill == crate::couch::BUILDING && r.rect.intersects(row_band),
        _ => false,
    });
    assert!(
        !has_green_pill && has_amber_pill,
        "Mute Game Audio when muted must render amber BUILDING active tint, never green READY"
    );
}

#[test]
fn offline_cheats_clear_all_requires_confirmation_and_home_deadzone_matches_studio() {
    // 1. Offline Cheats Clear All requires an inline confirm step before emitting ClearOfflineCheats.
    let mut ui = CouchUi::new();
    ui.set_quick_drawer_open(true);
    ui.drawer.quick_opened_at = None;
    let cheats = [crate::couch::CheatRuleItem {
        label: "Infinite Turbo",
        enabled: true,
        line_count: 1,
    }];
    let snap = GameSnapshot {
        room: None,
        offline_cheats: Some(crate::couch::OfflineCheatsState {
            entries: &cheats,
            ..crate::couch::OfflineCheatsState::default()
        }),
        ..game()
    };
    let root = game_frame(&mut ui, &snap);
    click(&mut ui, &root, "Cheats");
    let cheats_frame = game_frame(&mut ui, &snap);
    click(&mut ui, &cheats_frame, "Clear All");
    let armed = game_frame(&mut ui, &snap);
    assert!(
        !armed
            .commands
            .iter()
            .any(|c| matches!(c, CouchCommand::ClearOfflineCheats { .. })),
        "first Clear All click must arm confirmation without clearing immediately"
    );
    assert!(
        unclipped_text_rect(&armed, "Confirm Clear All").is_some(),
        "arming Clear All must show Confirm Clear All"
    );
    click(&mut ui, &armed, "Confirm Clear All");
    let cleared = game_frame(&mut ui, &snap);
    assert!(
        cleared
            .commands
            .iter()
            .any(|c| matches!(c, CouchCommand::ClearOfflineCheats { .. })),
        "Confirm Clear All must emit ClearOfflineCheats"
    );

    // 2. Home Settings Stick Deadzone renders exact 13% (aligned with Controller Studio) and steps by 1%.
    let mut home_ui = CouchUi::new();
    let home_snap = CouchHomeSnapshot {
        home_settings: Some(crate::couch::HomeSettingsUi {
            deadzone_percent: 13,
            ..crate::couch::HomeSettingsUi::default()
        }),
        ..home()
    };
    home_ui.select_home_tab(HomeTab::Settings);
    let settings = home_frame_at(&mut home_ui, &home_snap, (1600, 1600));
    let pct_rect = unclipped_text_rect(&settings, "13%")
        .expect("Home Settings must display exact 13% deadzone matching Controller Studio");
    let plus_rect = unclipped_text_rect(&settings, "+").expect("Home Settings deadzone + button");
    assert!(
        (pct_rect.center().y - plus_rect.center().y).abs() < 4.0,
        "deadzone percentage ({pct_rect:?}) and + button ({plus_rect:?}) must align horizontally"
    );
    click(&mut home_ui, &settings, "+");
    let stepped = home_frame_at(&mut home_ui, &home_snap, (1600, 1600));
    assert!(
        stepped
            .commands
            .contains(&CouchCommand::SetStickDeadzonePercent(14)),
        "clicking + on 13% deadzone must emit SetStickDeadzonePercent(14), got {:?}",
        stepped.commands
    );
}

#[test]
fn home_settings_volume_slider_locks_horizontal_arrows_across_repeated_presses() {
    let mut ui = CouchUi::new();
    ui.set_ui_scale_mode(UiScaleMode::Couch);
    ui.select_home_tab(HomeTab::Settings);

    let build_rows = [crate::couch::BuildQueueRow {
        id: "a",
        title: "Alpha Racer",
        status: NativeStatus::InstantReady,
        work_label: "Ready",
        pace_label: None,
        trial: crate::couch::BuildTrialUi::NotTested,
        failure_reason: None,
        time_to_input_label: "Instant",
        native_readiness_label: "Not built",
        cache_bytes: 0,
        can_retry: false,
        can_stop: false,
    }];
    let make_snap = |volume_percent: u8| CouchHomeSnapshot {
        home_settings: Some(crate::couch::HomeSettingsUi {
            volume_percent,
            deadzone_percent: 12,
            rumble_enabled: true,
            ..crate::couch::HomeSettingsUi::default()
        }),
        build_center: Some(crate::couch::BuildCenterUi {
            automatic: Some(true),
            play_while_building: Some(true),
            engine_ready: true,
            engine_requirement: "Toolchain ready",
            play_state_label: "Idle",
            cache_total_bytes: 0,
            cache_entry_count: 0,
            active_count: 0,
            rows: &build_rows,
            native_setup: None,
        }),
        ..home()
    };

    // 1920x1080 @ Couch (1.25x) = 1536x864 logical -> two-column Settings layout with
    // Game Volume in the left column and Native Build Center ("Compile All Native") in the right column.
    let viewport = (1920, 1080);
    let mut vol = 50u8;
    let snap = make_snap(vol);
    let _ = home_frame_at(&mut ui, &snap, viewport);
    let slider_id = ui
        .home
        .volume_slider
        .expect("Home Settings must register volume_slider id");

    // Focus the Game Volume slider directly (matching keyboard Tab / D-pad Down onto the slider).
    ui.context().memory_mut(|m| m.request_focus(slider_id));
    let mut settle = ui.run_home(viewport, 1.0, &snap);
    settle.full_output.textures_delta.clear();
    assert!(
        ui.context().memory(|m| m.has_focus(slider_id)),
        "Game Volume slider must hold focus before pressing Right"
    );

    // Press Right 3 times via GamepadNavEvent::Right with an idle frame between each press
    // (matching a 60 fps host), verifying all 3 emit SetGameVolumePercent and focus never jumps
    // to the right column (e.g. "Compile All Native").
    for expected in [51u8, 52, 53] {
        let cur_snap = make_snap(vol);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let mut pressed_frame = ui.run_home(viewport, 1.0, &cur_snap);
        pressed_frame.full_output.textures_delta.clear();
        assert!(
            pressed_frame
                .commands
                .contains(&CouchCommand::GameAudio(crate::couch::GameAudioChange::Volume {
                    percent: expected,
                    commit: true,
                })),
            "Gamepad Right press must emit Volume({expected}), got {:?}",
            pressed_frame.commands
        );
        assert!(
            ui.context().memory(|m| m.has_focus(slider_id)),
            "focus must stay locked on Game Volume slider after Gamepad Right press (expected {expected})"
        );

        // Idle frame at 60 fps after host applies the new volume.
        vol = expected;
        let next_snap = make_snap(vol);
        let mut idle = ui.run_home(viewport, 1.0, &next_snap);
        idle.full_output.textures_delta.clear();
        assert!(
            ui.context().memory(|m| m.has_focus(slider_id)),
            "focus must remain on Game Volume slider across idle frame (vol={vol})"
        );
    }

    // Also verify 3 consecutive raw keyboard ArrowRight presses with idle frames keep focus locked.
    for expected in [54u8, 55, 56] {
        let cur_snap = make_snap(vol);
        ui.push_event(egui::Event::Key {
            key: egui::Key::ArrowRight,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut pressed_frame = ui.run_home(viewport, 1.0, &cur_snap);
        pressed_frame.full_output.textures_delta.clear();
        assert!(
            pressed_frame
                .commands
                .contains(&CouchCommand::GameAudio(crate::couch::GameAudioChange::Volume {
                    percent: expected,
                    commit: true,
                })),
            "Keyboard ArrowRight must emit Volume({expected}), got {:?}",
            pressed_frame.commands
        );
        assert!(
            ui.context().memory(|m| m.has_focus(slider_id)),
            "focus must stay locked on Game Volume slider after Keyboard ArrowRight (expected {expected})"
        );
        vol = expected;
        let next_snap = make_snap(vol);
        let mut idle = ui.run_home(viewport, 1.0, &next_snap);
        idle.full_output.textures_delta.clear();
        assert!(
            ui.context().memory(|m| m.has_focus(slider_id)),
            "focus must remain on Game Volume slider across idle frame after Keyboard ArrowRight"
        );
    }
}

#[test]
fn build_first_native_aot_ui_hides_instant_play_and_fits_all_ui_scales_unclipped() {
    use crate::couch::{
        GameSettingsModalState, HomeSettingsUi, HomebrewCatalogState, HomebrewGameItem,
        HomebrewInstallStatus, HomebrewShelfUi, SaveChipChoice, UiScaleMode,
    };

    let viewport = (1280u32, 720u32);
    let run_scaled = |ui: &mut CouchUi, snap: &CouchHomeSnapshot<'_>| -> CouchFrame {
        let mut f1 = ui.run_home(viewport, 1.0, snap);
        f1.full_output.textures_delta.clear();
        let mut f2 = ui.run_home(viewport, 1.0, snap);
        f2.full_output.textures_delta.clear();
        f2.commands.splice(0..0, f1.commands);
        f2
    };

    for mode in UiScaleMode::ALL {
        let scale = mode.factor();
        let logical_w = viewport.0 as f32 / scale;
        let logical_h = viewport.1 as f32 / scale;
        let tag = format!("scale={mode:?} ({logical_w:.1}x{logical_h:.1})");

        // 1. Launch Dock surfaces crisp Native AOT states across all four statuses with zero "Instant Play".
        for (status, expected_label) in [
            (NativeStatus::Ready, "Ready"),
            (NativeStatus::Queued, "Preparing..."),
            (NativeStatus::Compiling, "Compiling..."),
            (NativeStatus::InstantReady, "Needs Setup"),
            (NativeStatus::Unavailable, "Needs Setup"),
        ] {
            let games = [CouchGame {
                native: status,
                ..GAMES[0]
            }];
            let snap = CouchHomeSnapshot {
                games: &games,
                automatic_native: Some(true),
                ..home()
            };
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            let frame = run_scaled(&mut ui, &snap);
            let texts = painted_text(&frame);
            assert!(
                texts.contains(&expected_label),
                "{tag} {status:?}: missing {expected_label:?} in {texts:?}"
            );
            assert!(
                texts.iter().all(|t| !t.contains("Instant Play")),
                "{tag} {status:?}: leaked Instant Play in {texts:?}"
            );
            let (unclipped, clip) = find_unclipped_text_rect(&frame, expected_label)
                .unwrap_or_else(|| panic!("{tag} {status:?}: missing rect for {expected_label:?}"));
            assert!(
                unclipped.left() >= -0.5
                    && unclipped.right() <= logical_w + 0.5
                    && unclipped.top() >= -0.5
                    && unclipped.bottom() <= logical_h + 0.5
                    && unclipped.left() >= clip.left() - 0.5
                    && unclipped.right() <= clip.right() + 0.5,
                "{tag} {status:?}: dock status {expected_label:?} clipped: unclipped={unclipped:?}, clip={clip:?}"
            );
        }

        // 2. Settings main section never exposes "Play while building" or "Instant Play".
        let hs = HomeSettingsUi {
            app_version: "0.1.0",
            engine_summary: "Native AOT",
            ..HomeSettingsUi::default()
        };
        let settings_snap = CouchHomeSnapshot {
            home_settings: Some(hs),
            automatic_native: Some(true),
            play_while_building: Some(false),
            ..home()
        };
        let mut settings_ui = CouchUi::new();
        settings_ui.set_ui_scale_mode(mode);
        settings_ui.select_home_tab(HomeTab::Settings);
        let settings_frame = run_scaled(&mut settings_ui, &settings_snap);
        let settings_texts = painted_text(&settings_frame);
        assert!(
            settings_texts.iter().all(|t| !t.contains("Instant Play") && !t.contains("Play while building")),
            "{tag}: Settings leaked Instant Play / Play while building: {settings_texts:?}"
        );

        // 3. Free Games shelf cards never expose "Instant Play".
        let hb_items = [HomebrewGameItem {
            id: "demo-game",
            title: "Demo Kart",
            author: "Community",
            genre: "Racing",
            license: "MIT",
            summary: Some("Open-source test racer."),
            size_bytes: 1_048_576,
            format: "z64",
            status: HomebrewInstallStatus::Available,
            cover: None,
        }];
        let hb_snap = CouchHomeSnapshot {
            homebrew: Some(HomebrewShelfUi {
                open: true,
                catalog: HomebrewCatalogState::Ready,
                entries: &hb_items,
                busy_id: None,
                notice: None,
            }),
            ..home()
        };
        let mut hb_ui = CouchUi::new();
        hb_ui.set_ui_scale_mode(mode);
        let hb_frame = run_scaled(&mut hb_ui, &hb_snap);
        let hb_texts = painted_text(&hb_frame);
        assert!(
            hb_texts.iter().all(|t| !t.contains("Instant Play")),
            "{tag}: Free Games leaked Instant Play: {hb_texts:?}"
        );

        // 4. Build-First waiting card (Building + Stopped) fits unclipped at every scale with no overlap.
        for (stage, expected_buttons) in [
            (
                LaunchStage::Building {
                    step: NativeStatus::Compiling,
                    elapsed: std::time::Duration::from_secs(9),
                },
                vec!["Cancel"],
            ),
            (
                LaunchStage::Stopped {
                    reason: "unsupported instruction",
                },
                vec!["Back", "Try Again", "Play in compatibility mode"],
            ),
        ] {
            let launch_snap = launch(stage);
            let mut launch_ui = CouchUi::new();
            launch_ui.set_ui_scale_mode(mode);
            let frame = run_scaled(&mut launch_ui, &launch_snap);
            assert_unclipped_horizontal_bounds(&frame, logical_w, &format!("{tag} launch"));
            let mut rects = Vec::new();
            for btn in expected_buttons {
                let (unclipped, clip) = find_unclipped_text_rect(&frame, btn)
                    .unwrap_or_else(|| panic!("{tag}: missing launch button {btn:?}"));
                assert!(
                    unclipped.left() >= -0.5
                        && unclipped.right() <= logical_w + 0.5
                        && unclipped.top() >= -0.5
                        && unclipped.bottom() <= logical_h + 0.5
                        && unclipped.left() >= clip.left() - 0.5
                        && unclipped.right() <= clip.right() + 0.5,
                    "{tag}: launch button {btn:?} clipped: unclipped={unclipped:?}, clip={clip:?}"
                );
                for (prev_name, prev_rect) in &rects {
                    assert!(
                        !unclipped.intersects(*prev_rect),
                        "{tag}: launch buttons {prev_name:?} and {btn:?} overlap: {prev_rect:?} vs {unclipped:?}"
                    );
                }
                rects.push((btn, unclipped));
            }
        }

        // 5. Per-Game Settings tucked-away Advanced / Compatibility Fallback stays unclipped across all scales.
        let gs_snap = CouchHomeSnapshot {
            game_settings: Some(GameSettingsModalState {
                game_id: "a",
                title: "Alpha Racer",
                raw_title: Some("ALPHA_RACER"),
                custom_title: None,
                genre: Some("Racing"),
                custom_genre: None,
                rom_sha256: Some("01"),
                save_chip: SaveChipChoice::Auto,
                detected_save_chip: Some("EEPROM 4K"),
                save_file_summary: "No save files yet",
                in_room: false,
                cheats: None,
                notice: None,
                native: NativeStatus::Ready,
                engine_unavailable_note: None,
            }),
            ..home()
        };
        let mut gs_ui = CouchUi::new();
        gs_ui.context().global_style_mut(|s| {
            s.animation_time = 0.0;
            s.scroll_animation = egui::style::ScrollAnimation::none();
        });
        gs_ui.set_ui_scale_mode(mode);
        // Use tall logical viewport for expansion check so ScrollArea doesn't hide bottom rows,
        // while keeping exact scaled width matching Compact 1x / Couch 1.25x / TV 1.5x.
        let tall_vp = (viewport.0, (1400.0 * scale).round() as u32);
        let mut c1 = gs_ui.run_home(tall_vp, 1.0, &gs_snap);
        c1.full_output.textures_delta.clear();
        let mut collapsed = gs_ui.run_home(tall_vp, 1.0, &gs_snap);
        collapsed.full_output.textures_delta.clear();
        assert_unclipped_horizontal_bounds(&collapsed, logical_w, &format!("{tag} per-game collapsed"));
        click(&mut gs_ui, &collapsed, "Advanced / Compatibility Fallback");
        let mut e1 = gs_ui.run_home(tall_vp, 1.0, &gs_snap);
        e1.full_output.textures_delta.clear();
        let mut expanded = gs_ui.run_home(tall_vp, 1.0, &gs_snap);
        expanded.full_output.textures_delta.clear();
        assert_unclipped_horizontal_bounds(&expanded, logical_w, &format!("{tag} per-game expanded"));
        let (toggle_rect, toggle_clip) =
            find_unclipped_text_rect(&expanded, "Use Compatibility Fallback")
                .unwrap_or_else(|| panic!("{tag}: missing Use Compatibility Fallback after expand"));
        assert!(
            toggle_rect.left() >= toggle_clip.left() - 0.5
                && toggle_rect.right() <= toggle_clip.right() + 0.5
                && toggle_rect.right() <= logical_w + 0.5,
            "{tag}: Use Compatibility Fallback clipped: unclipped={toggle_rect:?}, clip={toggle_clip:?}"
        );
    }

    // 6. In-game Quick Drawer tucks Switch to Compatibility Fallback behind Advanced disclosure.
    let mut drawer_ui = CouchUi::new();
    drawer_ui.context().global_style_mut(|s| s.animation_time = 0.0);
    drawer_ui.open_display_subview();
    drawer_ui.drawer.quick_opened_at = None;
    let native_game = GameSnapshot {
        engine: EngineMode::LocalNativeAot,
        native: NativeStatus::Ready,
        ..game()
    };
    let base = game_frame_at(&mut drawer_ui, &native_game, (1600, 2400));
    click(&mut drawer_ui, &base, "More Display, Textures & Engine");
    let more = game_frame_at(&mut drawer_ui, &native_game, (1600, 2400));
    assert!(label(&more, "Native AOT active").is_some());
    assert!(label(&more, "Instant Play").is_none());
    assert!(label(&more, "Switch to Compatibility Fallback").is_none());
    click(&mut drawer_ui, &more, "Advanced / Compatibility Fallback");
    let expanded = game_frame_at(&mut drawer_ui, &native_game, (1600, 2400));
    click(&mut drawer_ui, &expanded, "Switch to Compatibility Fallback");
    assert_eq!(
        game_frame_at(&mut drawer_ui, &native_game, (1600, 2400)).commands,
        [CouchCommand::SetEngineMode(EngineMode::InstantPlay)]
    );
}

#[test]
fn first_run_launch_card_takes_priority_over_ftue_onboarding() {
    use crate::couch::FtueState;

    let ftue = FtueState {
        visible: true,
        completed: false,
        indexed_game_count: 0,
        ..FtueState::default()
    };

    // 1. Fresh/empty shelf with pending Building launch shows progress & Cancel over FTUE.
    let building_snap = CouchHomeSnapshot {
        games: &[],
        ftue: Some(ftue),
        launch: Some(LaunchCard {
            title: "Alpha Racer",
            stage: LaunchStage::Building {
                step: NativeStatus::Compiling,
                elapsed: std::time::Duration::from_secs(7),
            },
        }),
        ..home()
    };
    let mut ui = CouchUi::new();
    let frame = home_frame(&mut ui, &building_snap);
    assert!(label(&frame, "Alpha Racer").is_some());
    assert!(label(&frame, "Compiling...").is_some());
    assert!(label(&frame, "Cancel").is_some());
    click(&mut ui, &frame, "Cancel");
    assert_eq!(
        home_frame(&mut ui, &building_snap).commands,
        [CouchCommand::CancelLaunch]
    );
    // Gamepad Back must cancel the launch, never emit SkipFtue.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    assert_eq!(
        home_frame(&mut ui, &building_snap).commands,
        [CouchCommand::CancelLaunch]
    );

    // 2. Fresh/empty shelf with Stopped launch shows failure recovery over FTUE.
    let stopped_snap = CouchHomeSnapshot {
        games: &[],
        ftue: Some(ftue),
        launch: Some(LaunchCard {
            title: "Alpha Racer",
            stage: LaunchStage::Stopped {
                reason: "unsupported instruction",
            },
        }),
        ..home()
    };
    let mut stopped_ui = CouchUi::new();
    let frame = home_frame(&mut stopped_ui, &stopped_snap);
    assert!(label(&frame, "Native build could not finish for this game.").is_some());
    for (btn, expected) in [
        ("Try Again", CouchCommand::RetryLaunch),
        ("Play in compatibility mode", CouchCommand::PlayOnDynamic),
        ("Back", CouchCommand::CancelLaunch),
    ] {
        click(&mut stopped_ui, &frame, btn);
        assert_eq!(home_frame(&mut stopped_ui, &stopped_snap).commands, [expected]);
    }
}

#[test]
fn per_game_fallback_scrolls_into_view_on_dpad_focus_at_720p_across_all_scales() {
    use crate::couch::{GameSettingsModalState, SaveChipChoice, UiScaleMode};

    let viewport = (1280u32, 720u32);
    let snap = CouchHomeSnapshot {
        game_settings: Some(GameSettingsModalState {
            game_id: "a",
            title: "Alpha Racer",
            raw_title: Some("ALPHA_RACER"),
            custom_title: None,
            genre: Some("Racing"),
            custom_genre: None,
            rom_sha256: Some("01"),
            save_chip: SaveChipChoice::Auto,
            detected_save_chip: Some("EEPROM 4K"),
            save_file_summary: "No save files yet",
            in_room: false,
            cheats: None,
            notice: None,
            native: NativeStatus::Failed {
                reason: "compiler error",
            },
            engine_unavailable_note: None,
        }),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..home()
    };

    for mode in UiScaleMode::ALL {
        let scale = mode.factor();
        let logical_w = viewport.0 as f32 / scale;
        let logical_h = viewport.1 as f32 / scale;
        let tag = format!("per-game fallback scale={mode:?} ({logical_w:.1}x{logical_h:.1})");

        let mut ui = CouchUi::new();
        ui.context().global_style_mut(|s| {
            s.animation_time = 0.0;
            s.scroll_animation = egui::style::ScrollAnimation::none();
        });
        ui.set_ui_scale_mode(mode);

        let step = |ui: &mut CouchUi| -> CouchFrame {
            let mut f1 = ui.run_home(viewport, 1.0, &snap);
            f1.full_output.textures_delta.clear();
            let mut f2 = ui.run_home(viewport, 1.0, &snap);
            f2.full_output.textures_delta.clear();
            f2.commands.splice(0..0, f1.commands);
            f2
        };

        // Initial paint, then step Down with D-pad until Advanced / Compatibility Fallback is expanded.
        let _ = step(&mut ui);
        let mut expanded = false;
        let mut visited: Vec<String> = Vec::new();
        for _ in 0..40 {
            ui.handle_gamepad_nav(GamepadNavEvent::Down);
            let frame = step(&mut ui);
            let focused_label = ui.context().memory(|m| m.focused()).map(|fid| {
                ui.context().viewport(|vp| {
                    vp.prev_pass
                        .widgets
                        .info(fid)
                        .and_then(|i| i.label.clone())
                        .unwrap_or_else(|| format!("{fid:?}"))
                })
            });
            if let Some(lbl) = &focused_label {
                visited.push(lbl.clone());
            }
            let focused_adv = focused_label.as_deref() == Some("Advanced / Compatibility Fallback")
                || ui.context().memory(|m| m.focused()).is_some_and(|fid| {
                    find_unclipped_text_rect(&frame, "Advanced / Compatibility Fallback").is_some_and(
                        |(text_rect, _)| {
                            ui.context().viewport(|vp| {
                                vp.prev_pass
                                    .widgets
                                    .get(fid)
                                    .is_some_and(|w| w.rect.intersects(text_rect))
                            })
                        },
                    )
                });
            if focused_adv {
                ui.handle_gamepad_nav(GamepadNavEvent::Activate);
                let _ = step(&mut ui);
                expanded = ui.home.game_settings_advanced_open;
                if expanded {
                    break;
                }
            }
        }
        assert!(
            expanded,
            "{tag}: failed to expand Advanced / Compatibility Fallback via D-pad; texts={:?}, visited={visited:?}",
            painted_text(&step(&mut ui))
        );

        // Press D-pad Down onto the one-time fallback button and verify it scrolls fully into view.
        ui.handle_gamepad_nav(GamepadNavEvent::Down);
        let frame = step(&mut ui);
        let (unclipped, clip) =
            find_unclipped_text_rect(&frame, "Launch Compatibility Fallback Once")
                .unwrap_or_else(|| panic!("{tag}: missing fallback button text"));
        assert!(
            unclipped.left() >= -0.5
                && unclipped.right() <= logical_w + 0.5
                && unclipped.top() >= -0.5
                && unclipped.bottom() <= logical_h + 0.5,
            "{tag}: focused fallback button outside viewport ({logical_w}x{logical_h}): {unclipped:?}"
        );
        assert!(
            unclipped.left() >= clip.left() - 0.5
                && unclipped.right() <= clip.right() + 0.5
                && unclipped.top() >= clip.top() - 0.5
                && unclipped.bottom() <= clip.bottom() + 0.5,
            "{tag}: focused fallback button clipped by scroll clip: unclipped={unclipped:?}, clip={clip:?}"
        );

        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let activated = step(&mut ui);
        assert!(
            activated
                .commands
                .contains(&CouchCommand::PlayDynamic { id: "a".to_owned() }),
            "{tag}: activating focused fallback button must emit PlayDynamic; got {:?}",
            activated.commands
        );
    }
}

#[test]
fn in_game_advanced_fallback_reachable_by_dpad_down_at_couch_and_tv_scales() {
    use crate::couch::UiScaleMode;

    let viewport = (1280u32, 720u32);
    let native_game = GameSnapshot {
        engine: EngineMode::LocalNativeAot,
        native: NativeStatus::Ready,
        glyph_set: InputGlyphSet::StandardAbxy,
        ..game()
    };

    for mode in [UiScaleMode::Couch, UiScaleMode::Tv] {
        let scale = mode.factor();
        let logical_w = viewport.0 as f32 / scale;
        let logical_h = viewport.1 as f32 / scale;
        let tag = format!("in-game drawer D-pad scale={mode:?} ({logical_w:.1}x{logical_h:.1})");

        let mut ui = CouchUi::new();
        ui.context().global_style_mut(|s| {
            s.animation_time = 0.0;
            s.scroll_animation = egui::style::ScrollAnimation::none();
        });
        ui.set_ui_scale_mode(mode);
        ui.open_display_subview();
        ui.drawer.quick_opened_at = None;

        let step = |ui: &mut CouchUi| -> CouchFrame {
            let mut f1 = ui.run_game(viewport, 1.0, &native_game);
            f1.full_output.textures_delta.clear();
            let mut f2 = ui.run_game(viewport, 1.0, &native_game);
            f2.full_output.textures_delta.clear();
            f2.commands.splice(0..0, f1.commands);
            f2
        };

        let is_label_focused = |ui: &CouchUi, frame: &CouchFrame, needle: &str| -> bool {
            let Some(fid) = ui.context().memory(|m| m.focused()) else {
                return false;
            };
            let Some((text_rect, _)) = find_unclipped_text_rect(frame, needle) else {
                return false;
            };
            ui.context().viewport(|vp| {
                vp.prev_pass
                    .widgets
                    .get(fid)
                    .is_some_and(|w| w.rect.intersects(text_rect))
            })
        };

        let _ = step(&mut ui);
        let mut opened_more = false;
        let mut opened_adv = false;
        let mut switched = false;
        let mut visited: Vec<String> = Vec::new();

        for _ in 0..80 {
            ui.handle_gamepad_nav(GamepadNavEvent::Down);
            let frame = step(&mut ui);
            let focused_label = ui.context().memory(|m| m.focused()).map(|fid| {
                ui.context().viewport(|vp| {
                    vp.prev_pass
                        .widgets
                        .info(fid)
                        .and_then(|i| i.label.clone())
                        .unwrap_or_else(|| format!("{fid:?}"))
                })
            });
            if let Some(lbl) = &focused_label {
                visited.push(lbl.clone());
            }

            if !opened_more
                && (focused_label.as_deref() == Some("More Display, Textures & Engine")
                    || is_label_focused(&ui, &frame, "More Display, Textures & Engine"))
            {
                ui.handle_gamepad_nav(GamepadNavEvent::Activate);
                let after = step(&mut ui);
                opened_more = label(&after, "16x Anisotropic Filtering").is_some();
                continue;
            }
            if opened_more
                && !opened_adv
                && (focused_label.as_deref() == Some("Advanced / Compatibility Fallback")
                    || is_label_focused(&ui, &frame, "Advanced / Compatibility Fallback"))
            {
                ui.handle_gamepad_nav(GamepadNavEvent::Activate);
                let _ = step(&mut ui);
                opened_adv = ui.drawer.advanced_engine_open;
                continue;
            }
            if opened_adv
                && (focused_label.as_deref() == Some("Switch to Compatibility Fallback")
                    || is_label_focused(&ui, &frame, "Switch to Compatibility Fallback"))
            {
                let (unclipped, clip) =
                    find_unclipped_text_rect(&frame, "Switch to Compatibility Fallback")
                        .unwrap_or_else(|| panic!("{tag}: missing Switch button rect"));
                assert!(
                    unclipped.top() >= -0.5
                        && unclipped.bottom() <= logical_h + 0.5
                        && unclipped.top() >= clip.top() - 0.5
                        && unclipped.bottom() <= clip.bottom() + 0.5,
                    "{tag}: focused Switch button clipped: unclipped={unclipped:?}, clip={clip:?}"
                );
                ui.handle_gamepad_nav(GamepadNavEvent::Activate);
                let act = step(&mut ui);
                switched = act
                    .commands
                    .contains(&CouchCommand::SetEngineMode(EngineMode::InstantPlay));
                break;
            }
        }

        assert!(
            opened_more,
            "{tag}: D-pad Down never reached More Display, Textures & Engine; texts={:?}, visited={visited:?}",
            painted_text(&step(&mut ui))
        );
        assert!(
            opened_adv,
            "{tag}: D-pad Down never reached Advanced / Compatibility Fallback; visited={visited:?}"
        );
        assert!(
            switched,
            "{tag}: D-pad Down never reached & activated Switch to Compatibility Fallback; visited={visited:?}"
        );
    }
}

#[test]
fn build_queue_renders_top_down_and_emits_reorder_cancel_all_and_concurrency() {
    use crate::couch::{
        BuildConcurrency, BuildQueueActiveItem, BuildQueueStage, BuildQueueUi,
        BuildQueueWaitingItem,
    };

    let active = [
        BuildQueueActiveItem {
            id: "act-1",
            title: "Alpenglow GP",
            stage: BuildQueueStage::Compiling,
            progress_percent: 52,
            elapsed: std::time::Duration::from_secs(24),
            foreground: false,
            compiler_jobs: 5,
        },
        BuildQueueActiveItem {
            id: "act-2",
            title: "Cinder Vale",
            stage: BuildQueueStage::Linking,
            progress_percent: 84,
            elapsed: std::time::Duration::from_secs(75),
            foreground: false,
            compiler_jobs: 5,
        },
    ];
    let waiting = [
        BuildQueueWaitingItem {
            id: "wait-1",
            title: "Starlight Harbor",
            position: 1,
            work_label: "Build",
            can_reorder: true,
        },
        BuildQueueWaitingItem {
            id: "wait-2",
            title: "Obsidian Drift",
            position: 2,
            work_label: "Build",
            can_reorder: true,
        },
        BuildQueueWaitingItem {
            id: "wait-3",
            title: "Cobalt Canyon",
            position: 3,
            work_label: "Verify",
            can_reorder: true,
        },
    ];
    let games = with_native([NativeStatus::InstantReady, NativeStatus::InstantReady]);
    let snap = CouchHomeSnapshot {
        games: &games,
        automatic_native: Some(true),
        build_queue: Some(BuildQueueUi {
            active: &active,
            waiting: &waiting,
            concurrency: BuildConcurrency::Auto,
            effective_slots: 2,
            total_core_budget: 10,
            per_slot_core_budget: 5,
        }),
        ..home()
    };

    let mut ui = CouchUi::new();
    let lib_frame = home_frame(&mut ui, &snap);
    let pill_text = "Building 2 \u{00B7} 3 queued";
    assert!(
        label(&lib_frame, pill_text).is_some(),
        "Library header pill missing; painted={:?}",
        painted_text(&lib_frame)
    );

    // Clicking the Library header pill opens the Build Queue panel.
    click(&mut ui, &lib_frame, pill_text);
    let q_frame = home_frame(&mut ui, &snap);
    assert!(ui.build_queue_open());
    assert!(label(&q_frame, "2 building \u{00B7} 3 queued").is_some());
    assert!(label(&q_frame, "ACTIVE NOW").is_some());
    assert!(label(&q_frame, "UP NEXT (3)").is_some());
    assert!(label(&q_frame, "Compiling").is_some());
    assert!(label(&q_frame, "Linking").is_some());

    // Strict top-down order: Active Now above Up Next, and #1 < #2 < #3.
    let y_active_1 = label(&q_frame, "Alpenglow GP").expect("active 1").y;
    let y_active_2 = label(&q_frame, "Cinder Vale").expect("active 2").y;
    let y_wait_1 = label(&q_frame, "Starlight Harbor").expect("wait 1").y;
    let y_wait_2 = label(&q_frame, "Obsidian Drift").expect("wait 2").y;
    let y_wait_3 = label(&q_frame, "Cobalt Canyon").expect("wait 3").y;
    assert!(y_active_1 < y_active_2);
    assert!(y_active_2 < y_wait_1);
    assert!(y_wait_1 < y_wait_2);
    assert!(y_wait_2 < y_wait_3);

    // Collect button centers sorted top-to-bottom by label.
    let positions_for = |frame: &CouchFrame, text: &str| -> Vec<Pos2> {
        let mut pts: Vec<Pos2> = frame
            .full_output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .collect();
        pts.sort_by(|a, b| a.y.total_cmp(&b.y));
        pts
    };

    let click_at = |ui: &mut CouchUi, pos: Pos2| {
        ui.push_event(egui::Event::PointerMoved(pos));
        ui.push_event(button(pos, true));
        ui.push_event(button(pos, false));
    };

    // Row 2 ("Obsidian Drift") -> Top / Up / Down / Remove emit exact commands.
    let tops = positions_for(&q_frame, "Top");
    assert_eq!(tops.len(), 3);
    click_at(&mut ui, tops[1]);
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::BuildQueueMoveTop {
            id: "wait-2".into()
        }]
    );

    let ups = positions_for(&q_frame, "Up");
    click_at(&mut ui, ups[2]);
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::BuildQueueMoveUp {
            id: "wait-3".into()
        }]
    );

    let downs = positions_for(&q_frame, "Down");
    click_at(&mut ui, downs[0]);
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::BuildQueueMoveDown {
            id: "wait-1".into()
        }]
    );

    let removes = positions_for(&q_frame, "Remove");
    click_at(&mut ui, removes[1]);
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::StopNative {
            id: "wait-2".into()
        }]
    );

    // Active Cancel button emits StopNative for the active build.
    let cancels = positions_for(&q_frame, "Cancel");
    assert_eq!(cancels.len(), 2);
    click_at(&mut ui, cancels[0]);
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::StopNative {
            id: "act-1".into()
        }]
    );

    // Concurrency selector emits SetBuildConcurrency.
    click(&mut ui, &q_frame, "1");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::SetBuildConcurrency(BuildConcurrency::One)]
    );

    // Cancel All emits CancelAllNativeBuilds.
    click(&mut ui, &q_frame, "Cancel All");
    assert_eq!(
        home_frame(&mut ui, &snap).commands,
        [CouchCommand::CancelAllNativeBuilds]
    );

    // Back closes the Build Queue cleanly.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    let _ = home_frame(&mut ui, &snap);
    assert!(!ui.build_queue_open());
}

#[test]
fn build_queue_dpad_focus_containment_scroll_and_unclipped_across_scales() {
    use crate::couch::focus::FocusZoneId;
    use crate::couch::{
        BuildConcurrency, BuildQueueActiveItem, BuildQueueStage, BuildQueueUi,
        BuildQueueWaitingItem,
    };

    let active = [
        BuildQueueActiveItem {
            id: "act-1",
            title: "Alpenglow Grand Prix Championship Edition",
            stage: BuildQueueStage::Discovering,
            progress_percent: 18,
            elapsed: std::time::Duration::from_secs(9),
            foreground: false,
            compiler_jobs: 4,
        },
        BuildQueueActiveItem {
            id: "act-2",
            title: "Cinder Vale Expedition",
            stage: BuildQueueStage::Verifying,
            progress_percent: 94,
            elapsed: std::time::Duration::from_secs(62),
            foreground: false,
            compiler_jobs: 4,
        },
    ];
    let waiting_titles: Vec<String> = (1..=10).map(|i| format!("Queue Game {i:02}")).collect();
    let waiting_ids: Vec<String> = (1..=10).map(|i| format!("wait-{i:02}")).collect();
    let waiting: Vec<BuildQueueWaitingItem<'_>> = (0..10)
        .map(|i| BuildQueueWaitingItem {
            id: &waiting_ids[i],
            title: &waiting_titles[i],
            position: i + 1,
            work_label: "Build",
            can_reorder: true,
        })
        .collect();
    let snap = CouchHomeSnapshot {
        automatic_native: Some(true),
        build_queue: Some(BuildQueueUi {
            active: &active,
            waiting: &waiting,
            concurrency: BuildConcurrency::Auto,
            effective_slots: 2,
            total_core_budget: 8,
            per_slot_core_budget: 4,
        }),
        ..home()
    };

    for (tag, mode, viewport) in [
        ("compact-720p", UiScaleMode::Compact, (1280, 720)),
        ("couch-720p", UiScaleMode::Couch, (1280, 720)),
        ("tv-720p", UiScaleMode::Tv, (1280, 720)),
        ("compact-1080p", UiScaleMode::Compact, (1920, 1080)),
        ("couch-1080p", UiScaleMode::Couch, (1920, 1080)),
        ("tv-1080p", UiScaleMode::Tv, (1920, 1080)),
    ] {
        let mut ui = CouchUi::new();
        ui.set_ui_scale_mode(mode);
        ui.set_build_queue_open(true);
        let _ = home_frame_at(&mut ui, &snap, viewport);

        let scale = mode.factor();
        let logical_w = viewport.0 as f32 / scale;
        let zone = ui
            .focus_graph()
            .zones()
            .iter()
            .find(|z| z.id() == FocusZoneId::HOME_BUILD_QUEUE)
            .unwrap_or_else(|| panic!("{tag}: HOME_BUILD_QUEUE zone missing"));
        assert!(
            zone.enabled_controls().count() >= 10,
            "{tag}: expected rich focusable controls in Build Queue"
        );
        for ctrl in zone.enabled_controls() {
            let rect = zone
                .control_rect(ctrl.id)
                .unwrap_or_else(|| panic!("{tag}: missing rect for control {:?}", ctrl.id));
            assert!(
                rect.height() >= 31.5,
                "{tag}: control {:?} height {:.1}pt < 32pt",
                ctrl.id,
                rect.height()
            );
            assert!(
                rect.left() >= -0.5 && rect.right() <= logical_w + 1.0,
                "{tag}: control {:?} horizontally clipped: rect={rect:?}, logical_w={logical_w}",
                ctrl.id
            );
        }

        // PrevTab / NextTab stay contained inside Build Queue and never switch tabs.
        let initial_tab = ui.home_tab();
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let _ = home_frame_at(&mut ui, &snap, viewport);
        assert_eq!(ui.home_tab(), initial_tab, "{tag}: NextTab leaked out");
        assert!(ui.build_queue_open(), "{tag}: Build Queue closed unexpectedly");

        // D-pad Down traverses deep into the waiting list while staying strictly inside
        // FocusZoneId::HOME_BUILD_QUEUE and scrolling focused controls into the viewport.
        let mut seen_ids = std::collections::HashSet::new();
        for _ in 0..24 {
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let _ = home_frame_at(&mut ui, &snap, viewport);
            assert_eq!(
                ui.focus_graph().active_zone(),
                Some(FocusZoneId::HOME_BUILD_QUEUE),
                "{tag}: focus escaped HOME_BUILD_QUEUE"
            );
            if let Some(fid) = ui.context().memory(|m| m.focused()) {
                seen_ids.insert(fid);
            }
        }
        assert!(
            seen_ids.len() >= 10,
            "{tag}: expected D-pad Down to traverse >= 10 Build Queue controls, saw {}",
            seen_ids.len()
        );
    }
}

#[test]
fn build_queue_opening_via_dpad_initializes_focus_and_blocks_blind_activation() {
    use crate::couch::focus::FocusZoneId;
    use crate::couch::{
        BuildConcurrency, BuildQueueActiveItem, BuildQueueStage, BuildQueueUi,
        BuildQueueWaitingItem,
    };

    let active = [BuildQueueActiveItem {
        id: "act-1",
        title: "Alpenglow GP",
        stage: BuildQueueStage::Compiling,
        progress_percent: 42,
        elapsed: std::time::Duration::from_secs(18),
        foreground: false,
        compiler_jobs: 5,
    }];
    let waiting = [BuildQueueWaitingItem {
        id: "wait-1",
        title: "Starlight Harbor",
        position: 1,
        work_label: "Build",
        can_reorder: true,
    }];
    let games = with_native([NativeStatus::InstantReady, NativeStatus::InstantReady]);
    let snap = CouchHomeSnapshot {
        games: &games,
        automatic_native: Some(true),
        build_queue: Some(BuildQueueUi {
            active: &active,
            waiting: &waiting,
            concurrency: BuildConcurrency::Auto,
            effective_slots: 2,
            total_core_budget: 10,
            per_slot_core_budget: 5,
        }),
        ..home()
    };

    let pill_text = "Building 1 \u{00B7} 1 queued";
    let is_label_focused = |ui: &CouchUi, frame: &CouchFrame, needle: &str| -> bool {
        let Some(fid) = ui.context().memory(|m| m.focused()) else {
            return false;
        };
        if ui.context().viewport(|vp| {
            vp.prev_pass
                .widgets
                .info(fid)
                .and_then(|info| info.label.as_deref())
                == Some(needle)
        }) {
            return true;
        }
        let Some(pos) = label(frame, needle) else {
            return false;
        };
        ui.context().viewport(|vp| {
            vp.prev_pass
                .widgets
                .get(fid)
                .is_some_and(|w| w.rect.expand(4.0).contains(pos))
        })
    };

    let run_one = |ui: &mut CouchUi, snap: &CouchHomeSnapshot<'_>, viewport: (u32, u32)| {
        let mut frame = ui.run_home(viewport, 1.0, snap);
        frame.full_output.textures_delta.clear();
        frame
    };

    for (tag, mode, viewport) in [
        ("compact-720p", UiScaleMode::Compact, (1280, 720)),
        ("couch-1080p", UiScaleMode::Couch, (1920, 1080)),
        ("tv-720p", UiScaleMode::Tv, (1280, 720)),
    ] {
        // Path 1: Open Build Queue from Library header pill via real D-pad + A.
        let mut ui = CouchUi::new();
        ui.context().global_style_mut(|s| {
            s.animation_time = 0.;
            s.scroll_animation = egui::style::ScrollAnimation::none();
        });
        ui.set_ui_scale_mode(mode);
        let _ = home_frame_at(&mut ui, &snap, viewport);
        // Spatial navigation: Up from shelf enters Filter Row, then Right steps
        // horizontally across Filter Row without ejecting back to shelf.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let frame = home_frame_at(&mut ui, &snap, viewport);
        let mut reached_pill = is_label_focused(&ui, &frame, pill_text);
        if !reached_pill {
            for _ in 0..16 {
                ui.handle_gamepad_nav(GamepadNavEvent::Right);
                let frame = home_frame_at(&mut ui, &snap, viewport);
                if is_label_focused(&ui, &frame, pill_text) {
                    reached_pill = true;
                    break;
                }
            }
        }
        assert!(reached_pill, "{tag}: D-pad Up + Right never reached Library Build Queue pill");

        // Press A on pill -> transition frame opens Build Queue (no blind command yet).
        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let transition = run_one(&mut ui, &snap, viewport);
        assert!(ui.build_queue_open(), "{tag}: pill Activate did not open Build Queue");
        assert!(
            transition.commands.is_empty(),
            "{tag}: pill transition frame emitted unexpected commands: {:?}",
            transition.commands
        );

        // Even pressing A immediately before the first Build Queue render must
        // NOT blindly emit SetBuildConcurrency or any other command.
        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let first_modal = run_one(&mut ui, &snap, viewport);
        assert!(
            first_modal.commands.is_empty(),
            "{tag}: blind Activate before Build Queue focus emitted commands: {:?}",
            first_modal.commands
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_BUILD_QUEUE),
            "{tag}: first rendered Build Queue frame lost active_zone"
        );
        assert!(
            ui.focus_graph().active_control().is_some(),
            "{tag}: first rendered Build Queue frame lost active_control"
        );
        assert!(
            ui.context().memory(|m| m.focused()).is_some(),
            "{tag}: first rendered Build Queue frame lost egui focus"
        );

        // Path 2: Open Build Queue from Settings "Compile All (2)" via real D-pad + A.
        let mut ui = CouchUi::new();
        ui.context().global_style_mut(|s| {
            s.animation_time = 0.;
            s.scroll_animation = egui::style::ScrollAnimation::none();
        });
        ui.set_ui_scale_mode(mode);
        ui.select_home_tab(HomeTab::Settings);
        let _ = home_frame_at(&mut ui, &snap, viewport);
        let mut reached_compile = false;
        'find_compile: for _ in 0..40 {
            ui.handle_gamepad_nav(GamepadNavEvent::Down);
            let _ = home_frame_at(&mut ui, &snap, viewport);
            // Settle scroll_to_me so off-fold Settings controls at TV 1.5x (480pt) paint in view.
            let frame = home_frame_at(&mut ui, &snap, viewport);
            if is_label_focused(&ui, &frame, "Compile All (2)") {
                reached_compile = true;
                break 'find_compile;
            }
            // "Compile All (2)" sits beside "Open Build Queue" on the same horizontal row.
            if is_label_focused(&ui, &frame, "Open Build Queue") {
                ui.handle_gamepad_nav(GamepadNavEvent::Right);
                let frame = home_frame_at(&mut ui, &snap, viewport);
                if is_label_focused(&ui, &frame, "Compile All (2)") {
                    reached_compile = true;
                    break 'find_compile;
                }
            }
        }
        assert!(
            reached_compile,
            "{tag}: D-pad Down never reached Settings Compile All (2)"
        );
        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let open_frame = run_one(&mut ui, &snap, viewport);
        assert!(
            open_frame.commands.contains(&CouchCommand::CompileAllNative),
            "{tag}: Compile All (2) did not emit CompileAllNative: {:?}",
            open_frame.commands
        );
        assert!(ui.build_queue_open(), "{tag}: Compile All (2) did not open Build Queue");

        // First actual Build Queue render initializes focus deterministically inside HOME_BUILD_QUEUE.
        let first_modal = run_one(&mut ui, &snap, viewport);
        assert!(
            first_modal.commands.is_empty(),
            "{tag}: unexpected command on initial Build Queue frame: {:?}",
            first_modal.commands
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_BUILD_QUEUE),
            "{tag}: Settings->Compile All lost HOME_BUILD_QUEUE active_zone"
        );
        assert!(
            ui.focus_graph().active_control().is_some(),
            "{tag}: Settings->Compile All lost active_control"
        );
        assert!(
            ui.context().memory(|m| m.focused()).is_some(),
            "{tag}: Settings->Compile All lost egui focus"
        );
    }
}

#[test]
fn build_queue_active_schedules_periodic_repaint_deadline() {
    use crate::couch::{
        BuildConcurrency, BuildQueueActiveItem, BuildQueueStage, BuildQueueUi,
    };

    let active = [BuildQueueActiveItem {
        id: "act-1",
        title: "Alpenglow GP",
        stage: BuildQueueStage::Compiling,
        progress_percent: 45,
        elapsed: std::time::Duration::from_secs(12),
        foreground: false,
        compiler_jobs: 4,
    }];
    let active_snap = CouchHomeSnapshot {
        automatic_native: Some(true),
        build_queue: Some(BuildQueueUi {
            active: &active,
            waiting: &[],
            concurrency: BuildConcurrency::Auto,
            effective_slots: 2,
            total_core_budget: 8,
            per_slot_core_budget: 4,
        }),
        ..home()
    };

    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| s.animation_time = 0.);
    ui.set_build_queue_open(true);
    // Settle initial transition/focus frames.
    let _ = home_frame(&mut ui, &active_snap);
    let mut settled = ui.run_home(WINDOW, 1.0, &active_snap);
    settled.full_output.textures_delta.clear();
    let delay = settled
        .repaint_after
        .expect("active build must schedule a finite delayed repaint");
    assert!(
        delay <= std::time::Duration::from_millis(250),
        "expected active build repaint_after <= 250ms, got {delay:?}"
    );
    assert!(
        settled.full_output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
            <= std::time::Duration::from_millis(250)
    );

    // Once builds finish (idle), no periodic repaint timer stays armed.
    let idle_snap = CouchHomeSnapshot {
        automatic_native: Some(true),
        build_queue: Some(BuildQueueUi {
            active: &[],
            waiting: &[],
            concurrency: BuildConcurrency::Auto,
            effective_slots: 2,
            total_core_budget: 8,
            per_slot_core_budget: 4,
        }),
        ..home()
    };
    let _ = home_frame(&mut ui, &idle_snap);
    let mut idle_settled = ui.run_home(WINDOW, 1.0, &idle_snap);
    idle_settled.full_output.textures_delta.clear();
    assert!(
        idle_settled.repaint_after.is_none(),
        "idle build queue must not schedule periodic repaints: {:?}",
        idle_settled.repaint_after
    );
}

#[test]
fn launch_overlay_over_open_build_queue_keeps_launch_focus_and_stops_immediate_repaints() {
    use crate::couch::{BuildConcurrency, BuildQueueUi, LaunchCard, LaunchStage, NativeStatus};

    let idle_queue = BuildQueueUi {
        active: &[],
        waiting: &[],
        concurrency: BuildConcurrency::Auto,
        effective_slots: 2,
        total_core_budget: 8,
        per_slot_core_budget: 4,
    };
    let queue_snap = CouchHomeSnapshot {
        automatic_native: Some(true),
        build_queue: Some(idle_queue),
        ..home()
    };
    let launch_stopped_over_queue_snap = CouchHomeSnapshot {
        automatic_native: Some(true),
        build_queue: Some(idle_queue),
        launch: Some(LaunchCard {
            title: "Alpha Racer",
            stage: LaunchStage::Stopped {
                reason: "build stopped for test",
            },
        }),
        ..home()
    };
    let launch_building_over_queue_snap = CouchHomeSnapshot {
        automatic_native: Some(true),
        build_queue: Some(idle_queue),
        launch: Some(LaunchCard {
            title: "Alpha Racer",
            stage: LaunchStage::Building {
                step: NativeStatus::Compiling,
                elapsed: std::time::Duration::from_secs(4),
            },
        }),
        ..home()
    };

    let mut ui = CouchUi::new();
    ui.context().global_style_mut(|s| {
        s.animation_time = 0.;
        s.scroll_animation = egui::style::ScrollAnimation::none();
    });
    ui.set_build_queue_open(true);
    let _ = home_frame(&mut ui, &queue_snap);
    assert_eq!(
        ui.focus_graph().active_zone(),
        Some(FocusZoneId::HOME_BUILD_QUEUE)
    );

    // A launch overlay (e.g., dropping a single ROM) takes precedence while
    // `build_queue_open` remains true. Stale Build Queue focus is cleared,
    // D-pad navigation focuses HOME_LAUNCH cleanly, focus persists across
    // subsequent frames, and settled frames do NOT spam immediate repaints.
    let _ = home_frame(&mut ui, &launch_stopped_over_queue_snap);
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
    let _ = home_frame(&mut ui, &launch_stopped_over_queue_snap);
    let _ = home_frame(&mut ui, &launch_stopped_over_queue_snap);
    let mut settled = ui.run_home(WINDOW, 1.0, &launch_stopped_over_queue_snap);
    settled.full_output.textures_delta.clear();
    assert!(ui.build_queue_open());
    assert_eq!(
        ui.focus_graph().active_zone(),
        Some(FocusZoneId::HOME_LAUNCH),
        "launch overlay must own focus over an occluded Build Queue"
    );
    assert!(
        ui.focus_graph().active_control().is_some(),
        "launch overlay must retain an active focus control"
    );
    assert!(
        ui.context().memory(|m| m.focused()).is_some(),
        "launch overlay must retain egui keyboard/gamepad focus"
    );
    assert!(
        settled.repaint_after.is_none(),
        "settled static launch overlay over idle Build Queue must not schedule repaints: {:?}",
        settled.repaint_after
    );
    assert!(
        settled.full_output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
            > std::time::Duration::from_secs(1),
        "settled static launch overlay over Build Queue must not spam immediate repaints: {:?}",
        settled.full_output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    );

    // Building launch overlay over open Build Queue also keeps HOME_LAUNCH focus
    // after D-pad navigation and only uses its non-zero spinner cadence (never 0ms spam).
    let _ = home_frame(&mut ui, &launch_building_over_queue_snap);
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
    let _ = home_frame(&mut ui, &launch_building_over_queue_snap);
    let _ = home_frame(&mut ui, &launch_building_over_queue_snap);
    let mut building_settled = ui.run_home(WINDOW, 1.0, &launch_building_over_queue_snap);
    building_settled.full_output.textures_delta.clear();
    assert_eq!(
        ui.focus_graph().active_zone(),
        Some(FocusZoneId::HOME_LAUNCH)
    );
    assert!(ui.focus_graph().active_control().is_some());
    assert!(
        building_settled.full_output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
            > std::time::Duration::ZERO,
        "building launch overlay over open Build Queue must not request immediate 0ms repaint: {:?}, causes={:?}",
        building_settled.full_output.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        ui.context().repaint_causes()
    );
    // Activating the focused Cancel button on the launch overlay must emit
    // CancelLaunch instead of being swallowed by the occluded Build Queue.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
    let cancel_frame = home_frame(&mut ui, &launch_building_over_queue_snap);
    assert!(
        cancel_frame.commands.contains(&CouchCommand::CancelLaunch),
        "Activate on launch overlay over open Build Queue must emit CancelLaunch: {:?}",
        cancel_frame.commands
    );

    // Dismissing the launch overlay restores HOME_BUILD_QUEUE focus cleanly.
    let _ = home_frame(&mut ui, &queue_snap);
    let _ = home_frame(&mut ui, &queue_snap);
    assert_eq!(
        ui.focus_graph().active_zone(),
        Some(FocusZoneId::HOME_BUILD_QUEUE)
    );
    assert!(ui.focus_graph().active_control().is_some());
}

#[test]
fn native_speed_setup_ui_renders_states_emits_commands_and_transitions_to_ready() {
    use crate::couch::{BuildCenterUi, NativeSetupState, NativeSetupUi};

    let has_text_containing = |frame: &CouchFrame, needle: &str| -> bool {
        frame.full_output.shapes.iter().any(|clipped| match &clipped.shape {
            egui::Shape::Text(shape) => shape.galley.text().contains(needle),
            _ => false,
        })
    };

    let make_snap = |engine_ready: bool, setup: NativeSetupUi<'static>| CouchHomeSnapshot {
        build_center: Some(BuildCenterUi {
            automatic: engine_ready.then_some(true),
            play_while_building: engine_ready.then_some(false),
            engine_ready,
            engine_requirement: if engine_ready {
                "Local native engine ready."
            } else {
                "Native Speed setup required."
            },
            play_state_label: "Idle",
            cache_total_bytes: 0,
            cache_entry_count: 0,
            active_count: 0,
            rows: &[],
            native_setup: Some(setup),
        }),
        ..home()
    };

    let mut ui = CouchUi::new();
    ui.select_home_tab(HomeTab::Settings);

    // 1. NeedsInstall -> displays plain-English copy + Enable Native Speed -> StartNativeSpeedInstall.
    let needs_snap = make_snap(
        false,
        NativeSetupUi {
            summary: "Rust 1.100.0 + MSVC detected -- download Native Engine.",
            detail: Some("Your local compiler and linker will be reused automatically."),
            state: NativeSetupState::NeedsInstall {
                action_label: "Enable Native Speed",
                download_bytes: 38_000_000,
            },
        },
    );
    let frame = home_frame(&mut ui, &needs_snap);
    assert!(label(&frame, "Native Build Center").is_some());
    assert!(has_text_containing(&frame, "Rust 1.100.0 + MSVC detected"));
    click(&mut ui, &frame, "Enable Native Speed");
    assert_eq!(
        home_frame(&mut ui, &needs_snap).commands,
        [CouchCommand::StartNativeSpeedInstall]
    );

    // 2. NeedsAppleClt -> Install Command Line Tools + Re-check.
    let clt_snap = make_snap(
        false,
        NativeSetupUi {
            summary: "Install Apple Command Line Tools to enable Native Speed.",
            detail: Some("macOS needs Apple's linker."),
            state: NativeSetupState::NeedsAppleClt {
                action_label: "Install Command Line Tools",
                recheck_label: "Re-check",
            },
        },
    );
    let frame = home_frame(&mut ui, &clt_snap);
    click(&mut ui, &frame, "Install Command Line Tools");
    assert_eq!(
        home_frame(&mut ui, &clt_snap).commands,
        [CouchCommand::InstallAppleCommandLineTools]
    );
    let frame = home_frame(&mut ui, &clt_snap);
    click(&mut ui, &frame, "Re-check");
    assert_eq!(
        home_frame(&mut ui, &clt_snap).commands,
        [CouchCommand::RecheckNativeSetup]
    );

    // 3. Downloading -> live progress + phase label + Cancel -> CancelNativeSpeedInstall.
    let downloading_snap = make_snap(
        false,
        NativeSetupUi {
            summary: "Download Native Engine + Compiler (compiler reused across updates).",
            detail: Some("Compiler is cached independently and reused across app updates."),
            state: NativeSetupState::Installing {
                phase_label: "Downloading Engine...",
                received_bytes: 19_000_000,
                total_bytes: 38_000_000,
                step_index: 2,
                step_count: 2,
                cancelling: false,
            },
        },
    );
    let frame = home_frame(&mut ui, &downloading_snap);
    assert!(has_text_containing(&frame, "Downloading Engine..."));
    assert!(has_text_containing(&frame, "Step 2/2"));
    assert!(has_text_containing(&frame, "50%"));
    click(&mut ui, &frame, "Cancel");
    assert_eq!(
        home_frame(&mut ui, &downloading_snap).commands,
        [CouchCommand::CancelNativeSpeedInstall]
    );

    // 3b. Cancelling (B3) -> disables Cancel button and shows Cancelling... while worker drains.
    let cancelling_snap = make_snap(
        false,
        NativeSetupUi {
            summary: "Download Native Engine + Compiler (compiler reused across updates).",
            detail: None,
            state: NativeSetupState::Installing {
                phase_label: "Downloading Engine...",
                received_bytes: 19_000_000,
                total_bytes: 38_000_000,
                step_index: 2,
                step_count: 2,
                cancelling: true,
            },
        },
    );
    let frame = home_frame(&mut ui, &cancelling_snap);
    assert!(has_text_containing(&frame, "Cancelling..."));
    assert!(label(&frame, "Enable Native Speed").is_none());
    click(&mut ui, &frame, "Cancelling...");
    assert!(
        home_frame(&mut ui, &cancelling_snap).commands.is_empty(),
        "disabled Cancelling... button must emit zero commands"
    );

    // 4. Failed (pack download) -> actionable error + Retry -> StartNativeSpeedInstall.
    let failed_snap = make_snap(
        false,
        NativeSetupUi {
            summary: "Download Native Engine + Compiler (compiler reused across updates).",
            detail: None,
            state: NativeSetupState::Failed {
                error: "Security check failed: pack SHA-256 mismatch. Retry to download again.",
                retry_label: "Retry",
                retry_launches_clt: false,
            },
        },
    );
    let frame = home_frame(&mut ui, &failed_snap);
    assert!(has_text_containing(&frame, "Security check failed"));
    click(&mut ui, &frame, "Retry");
    assert_eq!(
        home_frame(&mut ui, &failed_snap).commands,
        [CouchCommand::StartNativeSpeedInstall]
    );

    // 4b. Failed Apple CLT launch (B4) -> Retry dispatches InstallAppleCommandLineTools!
    let failed_clt_snap = make_snap(
        false,
        NativeSetupUi {
            summary: "Install Apple Command Line Tools to enable Native Speed.",
            detail: None,
            state: NativeSetupState::Failed {
                error: "xcode-select --install failed: user cancelled",
                retry_label: "Retry Command Line Tools",
                retry_launches_clt: true,
            },
        },
    );
    let frame = home_frame(&mut ui, &failed_clt_snap);
    assert!(has_text_containing(&frame, "xcode-select --install failed"));
    click(&mut ui, &frame, "Retry Command Line Tools");
    assert_eq!(
        home_frame(&mut ui, &failed_clt_snap).commands,
        [CouchCommand::InstallAppleCommandLineTools]
    );

    // 5. Transition smoothly to Ready (no stale Enable/Cancel/Retry buttons).
    let ready_snap = make_snap(
        true,
        NativeSetupUi {
            summary: "Native Speed ready (Rust 1.100.0 + MSVC detected).",
            detail: None,
            state: NativeSetupState::Ready,
        },
    );
    let frame = home_frame(&mut ui, &ready_snap);
    assert!(has_text_containing(&frame, "Native Speed ready"));
    assert!(label(&frame, "Enable Native Speed").is_none());
    assert!(label(&frame, "Cancel").is_none());
}

#[test]
fn native_speed_setup_dpad_focus_and_unclipped_layout_across_desk_couch_tv_scales() {
    use crate::couch::focus::FocusZoneId;
    use crate::couch::{
        BuildCenterUi, BuildQueueRow, BuildTrialUi, HomeSettingsUi, NativeSetupState,
        NativeSetupUi, NativeStatus,
    };

    let populated_rows = [BuildQueueRow {
        id: "alpha",
        title: "Alpenglow GP",
        status: NativeStatus::Failed {
            reason: "linker missing",
        },
        work_label: "Build",
        pace_label: Some("Idle"),
        trial: BuildTrialUi::NotTested,
        failure_reason: Some("linker missing"),
        time_to_input_label: "Instant",
        native_readiness_label: "Failed",
        cache_bytes: 1_048_576,
        can_retry: true,
        can_stop: false,
    }];

    let states: [(&str, bool, NativeSetupUi<'_>, Option<&str>, bool); 6] = [
        (
            "ready-with-queue",
            true,
            NativeSetupUi {
                summary: "Native Speed ready (Rust 1.100.0 + Apple CLT detected).",
                detail: None,
                state: NativeSetupState::Ready,
            },
            None,
            true,
        ),
        (
            "needs-install",
            false,
            NativeSetupUi {
                summary: "Download Native Engine + Compiler (compiler reused across updates).",
                detail: Some("Compiler is cached independently and reused across app updates."),
                state: NativeSetupState::NeedsInstall {
                    action_label: "Enable Native Speed",
                    download_bytes: 113_000_000,
                },
            },
            Some("Enable Native Speed"),
            false,
        ),
        (
            "needs-apple-clt",
            false,
            NativeSetupUi {
                summary: "Install Apple Command Line Tools to enable Native Speed.",
                detail: Some("macOS needs Apple's linker. Select Re-check after finishing."),
                state: NativeSetupState::NeedsAppleClt {
                    action_label: "Install Command Line Tools",
                    recheck_label: "Re-check",
                },
            },
            Some("Install Command Line Tools"),
            false,
        ),
        (
            "manual-required",
            false,
            NativeSetupUi {
                summary: "Install system C compiler and linker to enable Native Speed.",
                detail: None,
                state: NativeSetupState::ManualRequired {
                    command_hint: Some("sudo apt-get install build-essential"),
                },
            },
            Some("Re-check Setup"),
            false,
        ),
        (
            "downloading",
            false,
            NativeSetupUi {
                summary: "Download Native Engine + Compiler (compiler reused across updates).",
                detail: None,
                state: NativeSetupState::Installing {
                    phase_label: "Downloading Engine...",
                    received_bytes: 12_500_000,
                    total_bytes: 38_000_000,
                    step_index: 1,
                    step_count: 2,
                    cancelling: false,
                },
            },
            Some("Cancel"),
            true,
        ),
        (
            "failed-clt",
            false,
            NativeSetupUi {
                summary: "Install Apple Command Line Tools to enable Native Speed.",
                detail: None,
                state: NativeSetupState::Failed {
                    error: "Not enough free disk space: need 350 MB free, only 120 MB available.",
                    retry_label: "Retry Command Line Tools",
                    retry_launches_clt: true,
                },
            },
            Some("Retry Command Line Tools"),
            false,
        ),
    ];

    for (scale_tag, mode, viewport) in [
        ("desk-720p", UiScaleMode::Compact, (1280, 720)),
        ("couch-720p", UiScaleMode::Couch, (1280, 720)),
        ("tv-720p", UiScaleMode::Tv, (1280, 720)),
        ("desk-1080p", UiScaleMode::Compact, (1920, 1080)),
        ("couch-1080p", UiScaleMode::Couch, (1920, 1080)),
        ("tv-1080p", UiScaleMode::Tv, (1920, 1080)),
    ] {
        let logical_w = viewport.0 as f32 / mode.factor();
        let logical_h = viewport.1 as f32 / mode.factor();
        for (state_tag, engine_ready, setup, expected_button, with_rows) in states {
            let snap = CouchHomeSnapshot {
                home_settings: Some(HomeSettingsUi {
                    volume_percent: 75,
                    deadzone_percent: 12,
                    rumble_enabled: true,
                    ..HomeSettingsUi::default()
                }),
                build_center: Some(BuildCenterUi {
                    automatic: engine_ready.then_some(true),
                    play_while_building: engine_ready.then_some(false),
                    engine_ready,
                    engine_requirement: if engine_ready {
                        "Local native engine ready."
                    } else {
                        "Native Speed setup required."
                    },
                    play_state_label: "Idle",
                    cache_total_bytes: if with_rows { 1_048_576 } else { 0 },
                    cache_entry_count: usize::from(with_rows),
                    active_count: usize::from(with_rows),
                    rows: if with_rows { &populated_rows } else { &[] },
                    native_setup: Some(setup),
                }),
                ..home()
            };

            let mut ui = CouchUi::new();
            ui.context().global_style_mut(|s| {
                s.animation_time = 0.0;
                s.scroll_animation = egui::style::ScrollAnimation::none();
            });
            ui.set_ui_scale_mode(mode);
            ui.select_home_tab(HomeTab::Settings);
            let _ = home_frame_at(&mut ui, &snap, viewport);

            let zone = ui
                .focus_graph()
                .zones()
                .iter()
                .find(|z| z.id() == FocusZoneId::HOME_SETTINGS)
                .unwrap_or_else(|| panic!("{scale_tag}/{state_tag}: HOME_SETTINGS zone missing"));
            for ctrl in zone.enabled_controls() {
                let rect = zone.control_rect(ctrl.id).unwrap_or_else(|| {
                    panic!("{scale_tag}/{state_tag}: missing rect for {:?}", ctrl.id)
                });
                assert!(
                    rect.left() >= -0.5 && rect.right() <= logical_w + 1.0,
                    "{scale_tag}/{state_tag}: control {:?} horizontally clipped: rect={rect:?}, logical_w={logical_w}",
                    ctrl.id
                );
            }

            // Traverse Settings controls with D-pad Down so ScrollArea brings Native
            // Build Center and its action button into view with FULL vertical and
            // horizontal containment (zero clipping, zero offscreen focus).
            let mut visited = std::collections::HashSet::new();
            let mut saw_build_center = false;
            let mut saw_expected_btn = expected_button.is_none();
            for _ in 0..54 {
                let _ = ui.handle_gamepad_nav(GamepadNavEvent::Down);
                let _ = home_frame_at(&mut ui, &snap, viewport);
                let _ = home_frame_at(&mut ui, &snap, viewport);
                let frame = home_frame_at(&mut ui, &snap, viewport);
                if label(&frame, "Native Build Center").is_some() {
                    saw_build_center = true;
                }
                if let Some(btn_label) = expected_button {
                    if label(&frame, btn_label).is_some() {
                        saw_expected_btn = true;
                    }
                }
                if let Some(fid) = ui.context().memory(|m| m.focused()) {
                    visited.insert(fid);
                    if let Some(zone) = ui
                        .focus_graph()
                        .zones()
                        .iter()
                        .find(|z| z.id() == FocusZoneId::HOME_SETTINGS)
                    {
                        if let Some(rect) = zone.control_rect(fid) {
                            assert!(
                                rect.left() >= -0.5 && rect.right() <= logical_w + 1.0,
                                "{scale_tag}/{state_tag}: focused control {fid:?} clipped horizontally: {rect:?}"
                            );
                            assert!(
                                rect.top() >= -0.5 && rect.bottom() <= logical_h + 1.0,
                                "{scale_tag}/{state_tag}: focused control {fid:?} not fully contained vertically: {rect:?}, logical_h={logical_h}"
                            );
                        }
                    }
                }
            }
            assert!(
                !visited.is_empty(),
                "{scale_tag}/{state_tag}: D-pad Down visited zero controls in Settings"
            );
            assert!(
                saw_expected_btn,
                "{scale_tag}/{state_tag}: D-pad traversal never scrolled button {expected_button:?} into view"
            );
            if expected_button.is_some() {
                assert!(
                    saw_build_center,
                    "{scale_tag}/{state_tag}: Native Build Center never became visible during D-pad traversal"
                );
            }
        }
    }

    // Keyboard traversal (ArrowDown + Enter) reaches and activates Enable Native Speed cleanly.
    let kb_snap = CouchHomeSnapshot {
        build_center: Some(BuildCenterUi {
            automatic: None,
            play_while_building: None,
            engine_ready: false,
            engine_requirement: "Native Speed setup required.",
            play_state_label: "Idle",
            cache_total_bytes: 0,
            cache_entry_count: 0,
            active_count: 0,
            rows: &[],
            native_setup: Some(NativeSetupUi {
                summary: "Download Native Engine + Compiler (compiler reused across updates).",
                detail: None,
                state: NativeSetupState::NeedsInstall {
                    action_label: "Enable Native Speed",
                    download_bytes: 113_000_000,
                },
            }),
        }),
        ..home()
    };
    let mut kb_ui = CouchUi::new();
    kb_ui.context().global_style_mut(|s| {
        s.animation_time = 0.0;
        s.scroll_animation = egui::style::ScrollAnimation::none();
    });
    kb_ui.set_ui_scale_mode(UiScaleMode::Couch);
    kb_ui.select_home_tab(HomeTab::Settings);
    let _ = home_frame_at(&mut kb_ui, &kb_snap, (1280, 720));

    let mut activated_install = false;
    for _ in 0..32 {
        kb_ui.push_key(egui::Key::Tab, egui::Modifiers::NONE);
        let _ = home_frame_at(&mut kb_ui, &kb_snap, (1280, 720));
        let frame = home_frame_at(&mut kb_ui, &kb_snap, (1280, 720));
        if let Some(btn_pos) = label(&frame, "Enable Native Speed") {
            if let Some(fid) = kb_ui.context().memory(|m| m.focused()) {
                if let Some(zone) = kb_ui
                    .focus_graph()
                    .zones()
                    .iter()
                    .find(|z| z.id() == FocusZoneId::HOME_SETTINGS)
                {
                    if zone
                        .control_rect(fid)
                        .is_some_and(|r| r.contains(btn_pos))
                    {
                        kb_ui.push_key(egui::Key::Enter, egui::Modifiers::NONE);
                        let act = home_frame_at(&mut kb_ui, &kb_snap, (1280, 720));
                        if act
                            .commands
                            .contains(&CouchCommand::StartNativeSpeedInstall)
                        {
                            activated_install = true;
                            break;
                        }
                    }
                }
            }
        }
    }
    assert!(
        activated_install,
        "keyboard Tab + Enter must reach and activate Enable Native Speed"
    );
}
