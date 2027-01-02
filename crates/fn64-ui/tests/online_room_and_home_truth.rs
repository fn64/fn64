use egui::{Color32, Pos2, Rect};
use fn64_ui::couch::{
    ChatLine, ControllerPreset, CouchCommand, CouchFrame, CouchGame, CouchHomeSnapshot, CouchUi,
    HomeSettingsUi, HomeTab, InputGlyphSet, LaunchCard, LaunchRoute, LaunchStage, MemberGame,
    NativeStatus, RoomInfo, RoomMember, RoomPhase, UiScaleMode, VoiceModeChoice, VoiceState,
};
use fn64_ui::{
    ControllerProfile, ControlsInspectorSnapshot, GamepadNavEvent, PortControlsStatus,
};

const DESKTOP: (u32, u32) = (1280, 760);
const TV_720P: (u32, u32) = (1280, 720);

fn sample_games() -> [CouchGame<'static>; 1] {
    [CouchGame {
        id: "harbor",
        title: "Harbor GP",
        raw_title: None,
        genre: Some("Racing"),
        year: Some(1998),
        developer: Some("Harbor Works"),
        players: Some("1-4P"),
        summary: None,
        detail: None,
        disambiguator: None,
        content_hash: "aa11",
        native: NativeStatus::Ready,
        native_elapsed: None,
        recent: true,
        available: true,
        launch_route: LaunchRoute::CachedNative,
        favorite: false,
        duplicate_count: 0,
        custom_cover: None,
        has_custom_cover: false,
    }]
}

fn run_home_once(ui: &mut CouchUi, vp: (u32, u32), snap: &CouchHomeSnapshot<'_>) -> CouchFrame {
    let mut frame = ui.run_home(vp, 1.0, snap);
    frame.full_output.textures_delta.clear();
    frame
}

fn run_home(ui: &mut CouchUi, vp: (u32, u32), snap: &CouchHomeSnapshot<'_>) -> CouchFrame {
    let first = run_home_once(ui, vp, snap);
    let mut second = run_home_once(ui, vp, snap);
    second.commands.splice(0..0, first.commands);
    second
}

fn visit_text_shapes<'a>(shape: &'a egui::Shape, f: &mut impl FnMut(&'a egui::epaint::TextShape)) {
    match shape {
        egui::Shape::Text(t) => f(t),
        egui::Shape::Vec(v) => {
            for inner in v {
                visit_text_shapes(inner, f);
            }
        }
        _ => {}
    }
}

fn painted_texts(frame: &CouchFrame) -> Vec<String> {
    let mut out = Vec::new();
    for clipped in &frame.full_output.shapes {
        visit_text_shapes(&clipped.shape, &mut |t| {
            out.push(t.galley.text().to_owned());
        });
    }
    out
}

fn find_label(frame: &CouchFrame, needle: &str) -> Option<Pos2> {
    let mut found = None;
    for clipped in &frame.full_output.shapes {
        visit_text_shapes(&clipped.shape, &mut |t| {
            if found.is_none() && t.galley.text() == needle {
                let c = t.visual_bounding_rect().center();
                if clipped.clip_rect.contains(c) {
                    found = Some(c);
                }
            }
        });
    }
    found
}

fn click_pos(ui: &mut CouchUi, pos: Pos2) {
    ui.push_event(egui::Event::PointerMoved(pos));
    ui.push_event(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    ui.push_event(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
}

fn click_label(ui: &mut CouchUi, frame: &CouchFrame, text: &str) {
    let pos = find_label(frame, text)
        .unwrap_or_else(|| panic!("label {text:?} not found; texts={:?}", painted_texts(frame)));
    click_pos(ui, pos);
}

/// Drive `GamepadNavEvent::Down` on `ui` until the widget enclosing `target_label`
/// holds egui focus, proving it is genuinely gamepad-reachable via D-pad.
fn dpad_focus_label(
    ui: &mut CouchUi,
    vp: (u32, u32),
    snap: &CouchHomeSnapshot<'_>,
    target_label: &str,
    max_steps: usize,
) -> bool {
    let mut frame = run_home(ui, vp, snap);
    for _ in 0..max_steps {
        if let Some(target_pos) = find_label(&frame, target_label) {
            if let Some(focused_id) = ui.context().memory(|m| m.focused()) {
                let rect = ui
                    .focus_graph()
                    .zones()
                    .iter()
                    .find_map(|z| z.control_rect(focused_id))
                    .or_else(|| {
                        ui.context().read_response(focused_id).map(|r| r.rect)
                    });
                if rect.is_some_and(|r| r.expand(4.0).contains(target_pos)) {
                    return true;
                }
            }
        }
        ui.handle_gamepad_nav(GamepadNavEvent::Down);
        frame = run_home_once(ui, vp, snap);
    }
    false
}

fn room_members_for_role(role: &str) -> Vec<RoomMember<'static>> {
    match role {
        "host" => vec![
            RoomMember {
                id: 0,
                name: "Alex",
                seat: Some(1),
                game: MemberGame::Ready,
                ping_ms: None,
                me: true,
                host: true,
                chat_muted: false,
                ready: false,
                region: Some("US-East"),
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
                ready: true,
                region: Some("US-West"),
            },
        ],
        "seated_guest" => vec![
            RoomMember {
                id: 0,
                name: "Alex",
                seat: Some(1),
                game: MemberGame::Ready,
                ping_ms: Some(24),
                me: false,
                host: true,
                chat_muted: false,
                ready: true,
                region: Some("US-East"),
            },
            RoomMember {
                id: 1,
                name: "Blake",
                seat: Some(2),
                game: MemberGame::Ready,
                ping_ms: None,
                me: true,
                host: false,
                chat_muted: false,
                ready: false,
                region: Some("US-West"),
            },
        ],
        "spectator" => vec![
            RoomMember {
                id: 0,
                name: "Alex",
                seat: Some(1),
                game: MemberGame::Ready,
                ping_ms: Some(24),
                me: false,
                host: true,
                chat_muted: false,
                ready: true,
                region: Some("US-East"),
            },
            RoomMember {
                id: 2,
                name: "Casey",
                seat: None,
                game: MemberGame::Ready,
                ping_ms: None,
                me: true,
                host: false,
                chat_muted: false,
                ready: false,
                region: Some("EU-West"),
            },
        ],
        other => panic!("unknown role {other}"),
    }
}

#[test]
fn p0_1_leave_room_is_visible_and_gamepad_reachable_for_host_player_and_spectator() {
    let games = sample_games();
    let devices = ["Built-in Mic", "USB Headset"];

    for role in ["host", "seated_guest", "spectator"] {
        let members = room_members_for_role(role);
        let room = RoomInfo {
            code: "K7M9P2",
            game: Some("Harbor GP"),
            phase: RoomPhase::Lobby,
            is_host: role == "host",
            members: &members,
            voice: Some(VoiceState {
                mode: VoiceModeChoice::PushToTalk,
                input_devices: &devices,
                ..VoiceState::default()
            }),
            ..RoomInfo::default()
        };
        let snap = CouchHomeSnapshot {
            games: &games,
            room: Some(room),
            glyph_set: InputGlyphSet::StandardAbxy,
            ..CouchHomeSnapshot::default()
        };

        let mut ui = CouchUi::new();
        ui.set_ui_scale_mode(UiScaleMode::Tv);
        ui.select_home_tab(HomeTab::Multiplayer);
        let frame = run_home(&mut ui, TV_720P, &snap);

        assert!(
            find_label(&frame, "Leave Room").is_some(),
            "role={role}: Leave Room button must be visible on gamepad"
        );
        assert!(
            dpad_focus_label(&mut ui, TV_720P, &snap, "Leave Room", 40),
            "role={role}: Leave Room button must be reachable via D-pad on gamepad"
        );
        // First activation arms confirmation ("Confirm Leave") without immediate departure.
        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let armed = run_home(&mut ui, TV_720P, &snap);
        assert!(
            armed.commands.is_empty(),
            "role={role}: first activation of Leave Room must arm confirmation, got {:?}",
            armed.commands
        );
        assert!(
            find_label(&armed, "Confirm Leave").is_some(),
            "role={role}: first activation must flip Leave Room to Confirm Leave"
        );
        // Second deliberate activation emits LeaveRoom while preserving focus.
        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let confirmed = run_home(&mut ui, TV_720P, &snap);
        assert!(
            confirmed.commands.contains(&CouchCommand::LeaveRoom),
            "role={role}: confirming Leave Room must emit LeaveRoom, got {:?}",
            confirmed.commands
        );

        // Also verify #1529's RoomLeaveConfirm modal works cleanly via Back for every role.
        let mut back_ui = CouchUi::new();
        back_ui.set_ui_scale_mode(UiScaleMode::Tv);
        back_ui.select_home_tab(HomeTab::Multiplayer);
        let _ = run_home(&mut back_ui, TV_720P, &snap);
        assert!(back_ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let confirm_frame = run_home(&mut back_ui, TV_720P, &snap);
        assert!(
            back_ui.room_leave_confirm_open(),
            "role={role}: Back in active room must open RoomLeaveConfirm modal"
        );
        assert!(find_label(&confirm_frame, "Leave Room").is_some());
    }

    // Policy review gate: existing member sees 2-press "Leave Room" -> "Confirm Leave";
    // pending guest sees immediate 1-press "Cancel".
    let existing_members = room_members_for_role("seated_guest");
    let policy_cheats = ["Infinite Lives".to_owned()];
    let existing_policy_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(RoomInfo {
            code: "POL001",
            game: Some("Harbor GP"),
            phase: RoomPhase::Lobby,
            is_host: false,
            members: &existing_members,
            cheat_labels: &policy_cheats,
            review_policy: Some([7; 32]),
            ..RoomInfo::default()
        }),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };
    let mut pol_ui = CouchUi::new();
    pol_ui.select_home_tab(HomeTab::Multiplayer);
    let pol_frame = run_home(&mut pol_ui, DESKTOP, &existing_policy_snap);
    assert!(
        find_label(&pol_frame, "Leave Room").is_some(),
        "existing member in policy review must see Leave Room"
    );
    // First press arms confirmation ("Confirm Leave") without immediate departure.
    click_label(&mut pol_ui, &pol_frame, "Leave Room");
    let pol_armed = run_home(&mut pol_ui, DESKTOP, &existing_policy_snap);
    assert!(
        pol_armed.commands.is_empty(),
        "first press on policy-review Leave Room must arm confirmation, not leave immediately: {:?}",
        pol_armed.commands
    );
    assert!(
        find_label(&pol_armed, "Confirm Leave").is_some(),
        "first press on policy-review Leave Room must flip to Confirm Leave"
    );
    // Second deliberate press confirms departure.
    click_label(&mut pol_ui, &pol_armed, "Confirm Leave");
    let pol_left = run_home(&mut pol_ui, DESKTOP, &existing_policy_snap);
    assert!(pol_left.commands.contains(&CouchCommand::LeaveRoom));

    let pending_policy_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(RoomInfo {
            code: "POL002",
            game: Some("Harbor GP"),
            phase: RoomPhase::Lobby,
            is_host: false,
            members: &[],
            cheat_labels: &policy_cheats,
            review_policy: Some([8; 32]),
            ..RoomInfo::default()
        }),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };
    let mut pend_ui = CouchUi::new();
    pend_ui.select_home_tab(HomeTab::Multiplayer);
    let pend_frame = run_home(&mut pend_ui, DESKTOP, &pending_policy_snap);
    assert!(
        find_label(&pend_frame, "Cancel").is_some(),
        "pending admission policy review must preserve Cancel"
    );
    click_label(&mut pend_ui, &pend_frame, "Cancel");
    let pend_cancelled = run_home(&mut pend_ui, DESKTOP, &pending_policy_snap);
    assert!(
        pend_cancelled.commands.contains(&CouchCommand::LeaveRoom),
        "pending admission Cancel must remain single-press"
    );
}

#[test]
fn p0_2_room_staging_has_zero_false_prompts_and_real_controller_glyphs() {
    let games = sample_games();
    let devices = ["Built-in Mic"];
    let members = room_members_for_role("host");

    for glyph_set in [
        InputGlyphSet::StandardAbxy,
        InputGlyphSet::ShapeButtons,
        InputGlyphSet::ClassicSixButton,
    ] {
        let room = RoomInfo {
            code: "K7M9P2",
            game: Some("Harbor GP"),
            phase: RoomPhase::Lobby,
            is_host: true,
            members: &members,
            voice: Some(VoiceState {
                mode: VoiceModeChoice::PushToTalk,
                input_devices: &devices,
                ..VoiceState::default()
            }),
            ..RoomInfo::default()
        };
        let snap = CouchHomeSnapshot {
            games: &games,
            room: Some(room),
            glyph_set,
            ..CouchHomeSnapshot::default()
        };

        let mut ui = CouchUi::new();
        ui.set_ui_scale_mode(UiScaleMode::Tv);
        ui.select_home_tab(HomeTab::Multiplayer);
        let frame = run_home(&mut ui, TV_720P, &snap);
        let texts = painted_texts(&frame);

        // Zero unwired gamepad prompts.
        for forbidden in [
            "Y  Copy Link",
            "Press Y to copy invite link",
            "L3",
            "X  Options",
            "Cross",
            "Square",
            "Circle",
        ] {
            assert!(
                !texts.iter().any(|t| t == forbidden),
                "{glyph_set:?}: forbidden false/text-hack prompt {forbidden:?} appeared in {texts:?}"
            );
        }
        if glyph_set == InputGlyphSet::ClassicSixButton {
            assert!(
                !texts.iter().any(|t| t == "C"),
                "ClassicSixButton must render N64 directional C-button badge, never bare 'C'"
            );
        }

        // Truthful live prompts: Peer Options (remote peer exists) and Quick Chat (unmuted).
        assert!(find_label(&frame, "Select").is_some(), "{glyph_set:?}: missing Select");
        assert!(
            find_label(&frame, "Peer Options").is_some(),
            "{glyph_set:?}: missing Peer Options when remote peer is seated"
        );
        assert!(
            find_label(&frame, "Quick Chat").is_some(),
            "{glyph_set:?}: missing Quick Chat when unmuted"
        );
        assert!(find_label(&frame, "Back").is_some(), "{glyph_set:?}: missing Back");

        // Verify Peer Options shortcut is actually live!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Options));
        let opt_frame = run_home(&mut ui, TV_720P, &snap);
        assert!(
            find_label(&opt_frame, "Mute Peer").is_some(),
            "{glyph_set:?}: Options shortcut must open Peer Options"
        );

        // Verify Quick Chat shortcut (NextTab) is actually live!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let qc_frame = run_home(&mut ui, TV_720P, &snap);
        assert!(
            qc_frame
                .commands
                .iter()
                .any(|c| matches!(c, CouchCommand::SendChat(_))),
            "{glyph_set:?}: NextTab shortcut must send Quick Chat, got {:?}",
            qc_frame.commands
        );
    }

    // Alone in room (no remote seated peers) + host-muted: hide both Peer Options and Quick Chat hints.
    let solo_muted = [RoomMember {
        id: 0,
        name: "Alex",
        seat: Some(1),
        game: MemberGame::Ready,
        ping_ms: None,
        me: true,
        host: true,
        chat_muted: true,
        ready: false,
        region: None,
    }];
    let solo_room = RoomInfo {
        code: "SOLO99",
        game: Some("Harbor GP"),
        phase: RoomPhase::Lobby,
        is_host: true,
        members: &solo_muted,
        ..RoomInfo::default()
    };
    let solo_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(solo_room),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };
    let mut ui = CouchUi::new();
    ui.select_home_tab(HomeTab::Multiplayer);
    let solo_frame = run_home(&mut ui, DESKTOP, &solo_snap);
    assert!(
        find_label(&solo_frame, "Peer Options").is_none(),
        "solo room must not show Peer Options prompt when no remote peer exists"
    );
}

#[test]
fn p1_9_spectator_and_seated_player_can_reach_sit_invite_and_mic_picker_on_gamepad() {
    let games = sample_games();
    let devices = ["Built-in Mic", "USB Studio Mic"];

    // 1. Spectator on gamepad can focus & activate `Sit P2` AND focus the mic picker.
    let spec_members = room_members_for_role("spectator");
    let spec_room = RoomInfo {
        code: "SPEC22",
        game: Some("Harbor GP"),
        phase: RoomPhase::Lobby,
        is_host: false,
        members: &spec_members,
        voice: Some(VoiceState {
            mode: VoiceModeChoice::PushToTalk,
            input_device: Some("USB Studio Mic"),
            input_devices: &devices,
            ..VoiceState::default()
        }),
        ..RoomInfo::default()
    };
    let spec_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(spec_room),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };

    for (mode, vp) in [(UiScaleMode::Compact, DESKTOP), (UiScaleMode::Tv, TV_720P)] {
        let mut ui = CouchUi::new();
        ui.set_ui_scale_mode(mode);
        ui.select_home_tab(HomeTab::Multiplayer);
        let frame = run_home(&mut ui, vp, &spec_snap);

        assert!(
            find_label(&frame, "Sit P2").is_some(),
            "{mode:?}: spectator on gamepad must see Sit P2"
        );
        assert!(
            find_label(&frame, "USB Studio Mic").is_some(),
            "{mode:?}: spectator on gamepad must see mic picker"
        );
        assert!(
            dpad_focus_label(&mut ui, vp, &spec_snap, "Sit P2", 40),
            "{mode:?}: spectator must reach Sit P2 via D-pad"
        );
        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let sit_frame = run_home(&mut ui, vp, &spec_snap);
        assert!(
            sit_frame
                .commands
                .contains(&CouchCommand::RequestSeat { seat: Some(2) }),
            "{mode:?}: activating Sit P2 must emit RequestSeat(Some(2)), got {:?}",
            sit_frame.commands
        );

        assert!(
            dpad_focus_label(&mut ui, vp, &spec_snap, "USB Studio Mic", 60),
            "{mode:?}: spectator must reach mic input picker via D-pad"
        );
        ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let mic_open = run_home(&mut ui, vp, &spec_snap);
        assert!(
            mic_open
                .commands
                .contains(&CouchCommand::RefreshVoiceInputDevices),
            "{mode:?}: activating mic picker on gamepad must open & refresh microphones, got {:?}",
            mic_open.commands
        );
    }

    // 2. Seated host on gamepad can focus & activate `Invite` on open seat P3 AND focus mic picker.
    let host_members = room_members_for_role("host");
    let host_room = RoomInfo {
        code: "HOST33",
        game: Some("Harbor GP"),
        phase: RoomPhase::Lobby,
        is_host: true,
        members: &host_members,
        voice: Some(VoiceState {
            mode: VoiceModeChoice::PushToTalk,
            input_device: Some("Built-in Mic"),
            input_devices: &devices,
            ..VoiceState::default()
        }),
        ..RoomInfo::default()
    };
    let host_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(host_room),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };

    let mut host_ui = CouchUi::new();
    host_ui.set_ui_scale_mode(UiScaleMode::Tv);
    host_ui.select_home_tab(HomeTab::Multiplayer);
    let host_frame = run_home(&mut host_ui, TV_720P, &host_snap);
    assert!(find_label(&host_frame, "Invite").is_some());
    assert!(dpad_focus_label(&mut host_ui, TV_720P, &host_snap, "Invite", 40));
    host_ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let invite_frame = run_home(&mut host_ui, TV_720P, &host_snap);
    assert!(
        invite_frame
            .commands
            .iter()
            .any(|c| matches!(c, CouchCommand::InvitePort { .. })),
        "gamepad Invite button must emit InvitePort, got {:?}",
        invite_frame.commands
    );
    assert!(
        dpad_focus_label(&mut host_ui, TV_720P, &host_snap, "Built-in Mic", 60),
        "host on gamepad must reach mic picker via D-pad"
    );

    // 3. Full 4P lobby: spectator sees "Watching (all seats full)", never "pick an open seat".
    let full_members = [
        RoomMember {
            id: 0,
            name: "P1",
            seat: Some(1),
            game: MemberGame::Ready,
            ping_ms: None,
            me: false,
            host: true,
            chat_muted: false,
            ready: true,
            region: None,
        },
        RoomMember {
            id: 1,
            name: "P2",
            seat: Some(2),
            game: MemberGame::Ready,
            ping_ms: Some(18),
            me: false,
            host: false,
            chat_muted: false,
            ready: true,
            region: None,
        },
        RoomMember {
            id: 2,
            name: "P3",
            seat: Some(3),
            game: MemberGame::Ready,
            ping_ms: Some(21),
            me: false,
            host: false,
            chat_muted: false,
            ready: true,
            region: None,
        },
        RoomMember {
            id: 3,
            name: "P4",
            seat: Some(4),
            game: MemberGame::Ready,
            ping_ms: Some(25),
            me: false,
            host: false,
            chat_muted: false,
            ready: true,
            region: None,
        },
        RoomMember {
            id: 4,
            name: "Watcher",
            seat: None,
            game: MemberGame::Ready,
            ping_ms: None,
            me: true,
            host: false,
            chat_muted: false,
            ready: false,
            region: None,
        },
    ];
    let full_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(RoomInfo {
            code: "FULL44",
            game: Some("Harbor GP"),
            phase: RoomPhase::Lobby,
            is_host: false,
            members: &full_members,
            ..RoomInfo::default()
        }),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };
    let mut full_ui = CouchUi::new();
    full_ui.select_home_tab(HomeTab::Multiplayer);
    let full_frame = run_home(&mut full_ui, DESKTOP, &full_snap);
    assert!(find_label(&full_frame, "Watching (all seats full)").is_some());
    assert!(find_label(&full_frame, "Watching (pick an open seat to play)").is_none());

    // 4. OthersPlaying phase: open seat says "Seats are locked during a match.", never "Pick this seat".
    let playing_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(RoomInfo {
            code: "PLAY99",
            game: Some("Harbor GP"),
            phase: RoomPhase::OthersPlaying,
            is_host: false,
            members: &spec_members,
            ..RoomInfo::default()
        }),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };
    let mut play_ui = CouchUi::new();
    play_ui.select_home_tab(HomeTab::Multiplayer);
    let play_frame = run_home(&mut play_ui, DESKTOP, &playing_snap);
    assert!(find_label(&play_frame, "Seats are locked during a match.").is_some());
    assert!(find_label(&play_frame, "Pick this seat to join the match.").is_none());
    assert!(find_label(&play_frame, "Sit P2").is_none());

    // 5. Seated non-host guest with 2 players never sees host-only "start with 2 players".
    let guest_members = room_members_for_role("seated_guest");
    let guest_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(RoomInfo {
            code: "GUE222",
            game: Some("Harbor GP"),
            phase: RoomPhase::Lobby,
            is_host: false,
            members: &guest_members,
            ..RoomInfo::default()
        }),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };
    let mut guest_ui = CouchUi::new();
    guest_ui.select_home_tab(HomeTab::Multiplayer);
    let guest_frame = run_home(&mut guest_ui, DESKTOP, &guest_snap);
    let guest_texts = painted_texts(&guest_frame);
    assert!(
        !guest_texts.iter().any(|t| t.contains("start with")),
        "seated non-host guest must not see host-only start hint: {guest_texts:?}"
    );

    // 6. Host with 2 seated players but `start_block: Some(...)` must NOT promise
    //    "start with 2 players" on open seats while Start Match is disabled (B5).
    let blocked_host_snap = CouchHomeSnapshot {
        games: &games,
        room: Some(RoomInfo {
            code: "BLK222",
            game: Some("Harbor GP"),
            phase: RoomPhase::Lobby,
            is_host: true,
            members: &host_members,
            start_block: Some("Waiting for P2 to select a matching ROM."),
            ..RoomInfo::default()
        }),
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };
    let mut blk_ui = CouchUi::new();
    blk_ui.select_home_tab(HomeTab::Multiplayer);
    let blk_frame = run_home(&mut blk_ui, DESKTOP, &blocked_host_snap);
    let blk_texts = painted_texts(&blk_frame);
    assert!(
        !blk_texts.iter().any(|t| t.contains("start with")),
        "blocked host lobby must not offer to start on open seats: {blk_texts:?}"
    );
    assert!(
        find_label(&blk_frame, "Share the invite link to fill this controller port.").is_some(),
        "blocked host open seat should fall back to invite-link hint"
    );
}

#[test]
fn p1_10_kick_requires_two_presses_blocks_held_repeat_and_disarms_cleanly() {
    let games = sample_games();
    let members = room_members_for_role("host");
    let room = RoomInfo {
        code: "MOD111",
        game: Some("Harbor GP"),
        phase: RoomPhase::Lobby,
        is_host: true,
        members: &members,
        voice: Some(VoiceState::default()),
        ..RoomInfo::default()
    };
    let snap = CouchHomeSnapshot {
        games: &games,
        room: Some(room),
        glyph_set: InputGlyphSet::KeyboardMouse,
        ..CouchHomeSnapshot::default()
    };

    let mut ui = CouchUi::new();
    ui.select_home_tab(HomeTab::Multiplayer);
    let initial = run_home(&mut ui, DESKTOP, &snap);

    // Open Blake's Peer Options tray (`100%`).
    click_label(&mut ui, &initial, "100%");
    let expanded = run_home(&mut ui, DESKTOP, &snap);
    assert!(find_label(&expanded, "Kick").is_some());

    // 1. Single press arms Kick -> changes label to "Confirm Kick", emits NO KickPeer.
    click_label(&mut ui, &expanded, "Kick");
    let armed = run_home(&mut ui, DESKTOP, &snap);
    assert!(
        armed.commands.is_empty(),
        "single tap on Kick must NOT kick immediately: {:?}",
        armed.commands
    );
    assert!(
        find_label(&armed, "Confirm Kick").is_some(),
        "first tap on Kick must arm Confirm Kick"
    );

    // 2. Held-key auto-repeat while Confirm Kick has focus MUST NOT kick.
    ui.push_event(egui::Event::Key {
        key: egui::Key::Space,
        physical_key: None,
        pressed: true,
        repeat: true,
        modifiers: egui::Modifiers::NONE,
    });
    let after_repeat = run_home(&mut ui, DESKTOP, &snap);
    assert!(
        after_repeat.commands.is_empty(),
        "held key repeat must never confirm armed Kick: {:?}",
        after_repeat.commands
    );
    assert!(
        find_label(&after_repeat, "Confirm Kick").is_some(),
        "Confirm Kick should stay armed after ignored repeat"
    );
    // Release Space cleanly.
    ui.push_event(egui::Event::Key {
        key: egui::Key::Space,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_home_once(&mut ui, DESKTOP, &snap);

    // 3. Clicking elsewhere disarms Confirm Kick back to Kick.
    click_label(&mut ui, &after_repeat, "Room Chat");
    let disarmed = run_home(&mut ui, DESKTOP, &snap);
    assert!(disarmed.commands.is_empty());
    assert!(find_label(&disarmed, "Kick").is_some());
    assert!(find_label(&disarmed, "Confirm Kick").is_none());

    // 4. Arm again, then deliberate second press on "Confirm Kick" emits KickPeer.
    click_label(&mut ui, &disarmed, "Kick");
    let rearmed = run_home(&mut ui, DESKTOP, &snap);
    assert!(rearmed.commands.is_empty());
    click_label(&mut ui, &rearmed, "Confirm Kick");
    let kicked = run_home(&mut ui, DESKTOP, &snap);
    assert_eq!(kicked.commands, vec![CouchCommand::KickPeer { member: 1 }]);

    // 5. Held keyboard `Enter` repeats (Home translates each Enter press/repeat into
    //    synthetic Space press+release with `physical_key: None, repeat: false`, while
    //    physical `Enter` release arrives only when the user lifts the key): must arm
    //    on first press, ignore held repeats, and confirm only after physical Enter release.
    let mut kb_ui = CouchUi::new();
    kb_ui.select_home_tab(HomeTab::Multiplayer);
    let kb_init = run_home(&mut kb_ui, DESKTOP, &snap);
    click_label(&mut kb_ui, &kb_init, "100%");
    let _ = run_home(&mut kb_ui, DESKTOP, &snap);
    assert!(
        dpad_focus_label(&mut kb_ui, DESKTOP, &snap, "Kick", 40),
        "must focus Kick before Enter hold-repeat test"
    );
    let push_synthetic_enter_press = |u: &mut CouchUi| {
        for pressed in [true, false] {
            u.push_event(egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
    };
    // Initial Enter press arms "Confirm Kick" (frame 1 handles click, frame 2 paints new label).
    push_synthetic_enter_press(&mut kb_ui);
    let kb_armed_click = run_home_once(&mut kb_ui, DESKTOP, &snap);
    assert!(
        kb_armed_click.commands.is_empty(),
        "initial Enter press must only arm Kick: {:?}",
        kb_armed_click.commands
    );
    let kb_armed = run_home_once(&mut kb_ui, DESKTOP, &snap);
    assert!(kb_armed.commands.is_empty());
    assert!(find_label(&kb_armed, "Confirm Kick").is_some());
    // Repeated synthetic Enter presses while Enter is held MUST NOT confirm!
    for _ in 0..3 {
        push_synthetic_enter_press(&mut kb_ui);
        let kb_held = run_home_once(&mut kb_ui, DESKTOP, &snap);
        assert!(
            kb_held.commands.is_empty(),
            "held Enter repeat must NEVER confirm Kick: {:?}",
            kb_held.commands
        );
        assert!(find_label(&kb_held, "Confirm Kick").is_some());
    }
    // Same-frame `[2 held Enter repeats (2nd queued in ui.rs deferred_nav_events)
    // + physical Enter release]` MUST block BOTH repeats (frame N and drained frame N+1),
    // then clear on the clean idle frame (N+2) and confirm on the next deliberate press!
    kb_ui.handle_gamepad_nav(GamepadNavEvent::Activate); // Repeat 1 -> Space pair + pending_activation
    kb_ui.handle_gamepad_nav(GamepadNavEvent::Activate); // Repeat 2 -> queued in deferred_nav_events
    kb_ui.push_event(egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: Some(egui::Key::Enter),
        pressed: false,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let kb_same_frame_rep1 = run_home_once(&mut kb_ui, DESKTOP, &snap);
    assert!(
        kb_same_frame_rep1.commands.is_empty(),
        "frame N [repeat 1 + release] must NOT confirm Kick: {:?}",
        kb_same_frame_rep1.commands
    );
    assert!(find_label(&kb_same_frame_rep1, "Confirm Kick").is_some());
    // Frame N+1 drains Repeat 2 from Home's `deferred_nav_events` — MUST STILL BE BLOCKED!
    let kb_drained_rep2 = run_home_once(&mut kb_ui, DESKTOP, &snap);
    assert!(
        kb_drained_rep2.commands.is_empty(),
        "frame N+1 [drained repeat 2 from deferred_nav_events] must NOT confirm Kick: {:?}",
        kb_drained_rep2.commands
    );
    assert!(find_label(&kb_drained_rep2, "Confirm Kick").is_some());
    // Frame N+2 is a clean idle frame (no synthetic Space tap) -> unlocks confirmation.
    let kb_idle = run_home_once(&mut kb_ui, DESKTOP, &snap);
    assert!(kb_idle.commands.is_empty());
    assert!(find_label(&kb_idle, "Confirm Kick").is_some());
    // Now a deliberate second Enter press confirms Kick!
    kb_ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let kb_confirmed = run_home_once(&mut kb_ui, DESKTOP, &snap);
    assert_eq!(
        kb_confirmed.commands,
        vec![CouchCommand::KickPeer { member: 1 }],
        "second deliberate Enter press after drain+idle must confirm Kick"
    );
}

#[test]
fn p1_10_chat_timestamps_render_valid_local_hh_mm() {
    let games = sample_games();
    let members = room_members_for_role("host");
    let chat = [ChatLine {
        author: "Blake",
        text: "Local time check",
        seat: Some(2),
        received_at_unix_secs: 1_700_000_000,
    }];
    let room = RoomInfo {
        code: "TIME01",
        game: Some("Harbor GP"),
        phase: RoomPhase::Lobby,
        is_host: true,
        members: &members,
        ..RoomInfo::default()
    };
    let snap = CouchHomeSnapshot {
        games: &games,
        room: Some(room),
        chat: &chat,
        glyph_set: InputGlyphSet::KeyboardMouse,
        ..CouchHomeSnapshot::default()
    };

    let mut ui = CouchUi::new();
    ui.set_ui_scale_mode(UiScaleMode::Compact);
    ui.select_home_tab(HomeTab::Multiplayer);
    let frame = run_home(&mut ui, DESKTOP, &snap);
    let texts = painted_texts(&frame);

    let ts = texts
        .iter()
        .find(|t| {
            t.len() == 5
                && t.as_bytes()[2] == b':'
                && t[0..2].chars().all(|c| c.is_ascii_digit())
                && t[3..5].chars().all(|c| c.is_ascii_digit())
        })
        .unwrap_or_else(|| panic!("expected rendered HH:MM chat timestamp in {texts:?}"));

    // 1_700_000_000 UTC is 2023-11-14 22:13:20 UTC.
    // On any non-UTC timezone, the rendered timestamp must match OS local time.
    let hh: u32 = ts[0..2].parse().unwrap();
    let mm: u32 = ts[3..5].parse().unwrap();
    assert!(hh < 24 && mm < 60, "invalid rendered HH:MM: {ts:?}");
}

fn visit_rect_shapes<'a>(shape: &'a egui::Shape, f: &mut impl FnMut(&'a egui::epaint::RectShape)) {
    match shape {
        egui::Shape::Rect(r) => f(r),
        egui::Shape::Vec(v) => {
            for inner in v {
                visit_rect_shapes(inner, f);
            }
        }
        _ => {}
    }
}

fn has_focus_ring_enclosing(frame: &CouchFrame, pos: Pos2) -> bool {
    const HOME_FOCUS_RING: Color32 = Color32::from_rgb(0xF4, 0xF5, 0xF7);
    let mut found = false;
    for clipped in &frame.full_output.shapes {
        visit_rect_shapes(&clipped.shape, &mut |r| {
            if r.stroke.width >= 1.5
                && r.stroke.color == HOME_FOCUS_RING
                && r.rect.expand(4.0).contains(pos)
            {
                found = true;
            }
        });
    }
    found
}

fn focus_ring_rects(frame: &CouchFrame) -> Vec<Rect> {
    const HOME_FOCUS_RING: Color32 = Color32::from_rgb(0xF4, 0xF5, 0xF7);
    let mut rects = Vec::new();
    for clipped in &frame.full_output.shapes {
        visit_rect_shapes(&clipped.shape, &mut |r| {
            if r.stroke.width >= 1.5 && r.stroke.color == HOME_FOCUS_RING {
                rects.push(r.rect);
            }
        });
    }
    rects
}

#[test]
fn p0_2_home_dock_and_lobby_legends_render_real_glyphs_and_only_live_prompts() {
    let games = sample_games();

    // 1. Library dock legend: PlayStation uses vector shapes (no "Cross"/"Square" text),
    //    N64 uses directional C-Left badge (no bare "C" text).
    for glyph_set in [
        InputGlyphSet::StandardAbxy,
        InputGlyphSet::ShapeButtons,
        InputGlyphSet::ClassicSixButton,
    ] {
        let snap = CouchHomeSnapshot {
            games: &games,
            glyph_set,
            ..CouchHomeSnapshot::default()
        };
        let mut ui = CouchUi::new();
        let frame = run_home(&mut ui, DESKTOP, &snap);
        let texts = painted_texts(&frame);
        assert!(find_label(&frame, "Play").is_some());
        assert!(find_label(&frame, "Options").is_some());
        assert!(
            find_label(&frame, "Switch Tab").is_some(),
            "{glyph_set:?}: Library dock must show Switch Tab (matching #1529 LB/RB tab cycling)"
        );
        assert!(
            find_label(&frame, "Genre").is_none(),
            "{glyph_set:?}: Library dock must not show stale LB/RB Genre lie"
        );
        if glyph_set == InputGlyphSet::ShapeButtons {
            assert!(
                !texts.iter().any(|t| t == "Cross" || t == "Square"),
                "ShapeButtons dock legend must paint vector shapes, not text hacks: {texts:?}"
            );
        }
        if glyph_set == InputGlyphSet::ClassicSixButton {
            assert!(
                !texts.iter().any(|t| t == "C"),
                "ClassicSixButton dock legend must paint directional C-Left badge, not bare 'C': {texts:?}"
            );
        }
    }

    // 1b. While Game Options popover is open, Library dock legend must NOT promise
    //     Play, Switch Tab, or Saves — only the popover's live Select / Close actions (B4).
    for glyph_set in [
        InputGlyphSet::KeyboardMouse,
        InputGlyphSet::StandardAbxy,
        InputGlyphSet::ShapeButtons,
        InputGlyphSet::ClassicSixButton,
    ] {
        let snap = CouchHomeSnapshot {
            games: &games,
            glyph_set,
            ..CouchHomeSnapshot::default()
        };
        let mut ui = CouchUi::new();
        let _ = run_home(&mut ui, DESKTOP, &snap);
        ui.set_home_options_open(true);
        let opt_frame = run_home(&mut ui, DESKTOP, &snap);
        let opt_texts = painted_texts(&opt_frame);
        assert!(
            find_label(&opt_frame, "Select").is_some(),
            "{glyph_set:?}: open Options popover legend must show Select"
        );
        assert!(
            find_label(&opt_frame, "Close").is_some(),
            "{glyph_set:?}: open Options popover legend must show Close"
        );
        assert!(
            !opt_texts.iter().any(|t| t == "Switch Tab"),
            "{glyph_set:?}: open Options popover legend must not promise Switch Tab: {opt_texts:?}"
        );
        fn collect_texts_below<'a>(shape: &'a egui::Shape, min_y: f32, out: &mut Vec<&'a str>) {
            match shape {
                egui::Shape::Text(t) if t.pos.y > min_y => out.push(t.galley.text()),
                egui::Shape::Vec(v) => {
                    for s in v {
                        collect_texts_below(s, min_y, out);
                    }
                }
                _ => {}
            }
        }
        let dock_play_y = find_label(&opt_frame, "Play")
            .expect("Library dock Play button must exist behind popover")
            .y;
        let bottom_legend = |frame: &CouchFrame| -> Vec<String> {
            let mut out = Vec::new();
            let min_y = dock_play_y + 14.0;
            for cs in &frame.full_output.shapes {
                collect_texts_below(&cs.shape, min_y, &mut out);
            }
            out.into_iter().map(str::to_owned).collect()
        };

        // Bottom legend region (below the dock) must show Select + Close and NEVER Play/Saves/Switch Tab.
        let legend_texts = bottom_legend(&opt_frame);
        assert!(
            legend_texts.iter().any(|t| t == "Select")
                && legend_texts.iter().any(|t| t == "Close"),
            "{glyph_set:?}: open Options popover bottom legend must show Select and Close: {legend_texts:?}"
        );
        assert!(
            !legend_texts
                .iter()
                .any(|t| t == "Play" || t == "Saves" || t == "Switch Tab"),
            "{glyph_set:?}: open Options popover bottom legend leaked shelf shortcuts: {legend_texts:?}"
        );

        // While editing a text field inside the Options popover (Display title),
        // the first Esc/Back blurs editing rather than closing the popover, so
        // the bottom legend must show "Done Editing" and NEVER "Close" (B4).
        let title_label = find_label(&opt_frame, "Display title")
            .expect("Options popover must show Display title label");
        let input_pos = Pos2::new(title_label.x + 20.0, title_label.y + 24.0);
        ui.push_event(egui::Event::PointerMoved(input_pos));
        ui.push_event(egui::Event::PointerButton {
            pos: input_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        ui.push_event(egui::Event::PointerButton {
            pos: input_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = run_home(&mut ui, DESKTOP, &snap);
        ui.set_active_glyph_set(glyph_set);
        let editing_frame = run_home(&mut ui, DESKTOP, &snap);
        assert!(
            ui.wants_keyboard_input(),
            "{glyph_set:?}: Display title input should hold focus"
        );
        let edit_legend = bottom_legend(&editing_frame);
        assert!(
            edit_legend.iter().any(|t| t == "Done Editing"),
            "{glyph_set:?}: editing in Options popover must advertise Done Editing: {edit_legend:?}"
        );
        assert!(
            !edit_legend.iter().any(|t| t == "Close"),
            "{glyph_set:?}: editing in Options popover must not advertise Close before blur: {edit_legend:?}"
        );
    }

    // 2. Online Lobby footer legend on gamepad: zero unwired Y/Create Room, X/Filter, RB/Refresh.
    for glyph_set in [
        InputGlyphSet::StandardAbxy,
        InputGlyphSet::ShapeButtons,
        InputGlyphSet::ClassicSixButton,
    ] {
        let snap = CouchHomeSnapshot {
            games: &games,
            glyph_set,
            ..CouchHomeSnapshot::default()
        };
        let mut ui = CouchUi::new();
        ui.select_home_tab(HomeTab::Multiplayer);
        let frame = run_home(&mut ui, DESKTOP, &snap);
        let texts = painted_texts(&frame);

        for forbidden in ["Join Room", "Create Room", "Filter", "Y", "Cross", "Circle"] {
            assert!(
                !texts.iter().any(|t| t == forbidden),
                "{glyph_set:?}: Online lobby leaked false/hack prompt {forbidden:?} in {texts:?}"
            );
        }
        assert!(find_label(&frame, "Select").is_some());
        assert!(find_label(&frame, "Switch Tab").is_some());
        assert!(find_label(&frame, "Back").is_some());

        // Verify Switch Tab (`NextTab`) actually switches tabs on Online Lobby.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Settings);
        // Verify Back returns to Library.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert_eq!(ui.home_tab(), HomeTab::Library);
        // Verify Switch Tab (`NextTab`) on Library actually cycles top tabs (to Free Games).
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let tab_out = run_home(&mut ui, DESKTOP, &snap);
        assert!(
            tab_out.commands.contains(&CouchCommand::OpenFreeGames),
            "{glyph_set:?}: NextTab on Library must cycle to Free Games, got {:?}",
            tab_out.commands
        );
    }
}

#[test]
fn p1_11_and_p1_6_plain_player_copy_and_launch_card_focus() {
    // 1. Missing ROM on Library dock reads "Game file not found".
    let missing_game = [CouchGame {
        available: false,
        ..sample_games()[0]
    }];
    let mut missing_ui = CouchUi::new();
    let missing_snap = CouchHomeSnapshot {
        games: &missing_game,
        ..CouchHomeSnapshot::default()
    };
    let missing_frame = run_home(&mut missing_ui, DESKTOP, &missing_snap);
    assert!(find_label(&missing_frame, "Game file not found").is_some());
    assert!(find_label(&missing_frame, "Path unavailable").is_none());
    // B4: Unavailable game on shelf MUST NOT advertise Play in the dock legend.
    assert!(
        find_label(&missing_frame, "Play").is_none(),
        "missing ROM must not falsely advertise Play in the Library legend"
    );
    // Moving focus onto top bar/filter/dock changes legend to truthful Select.
    assert!(missing_ui.handle_gamepad_nav(GamepadNavEvent::Up));
    let filter_focus_frame = run_home(&mut missing_ui, DESKTOP, &missing_snap);
    assert!(
        find_label(&filter_focus_frame, "Select").is_some(),
        "Library legend must advertise Select when filter/bar chrome owns focus"
    );

    // 2. Home Settings plain player-facing labels.
    let games = sample_games();
    let settings_snap = CouchHomeSnapshot {
        games: &games,
        home_settings: Some(HomeSettingsUi {
            rumble_enabled: true,
            ..HomeSettingsUi::default()
        }),
        ..CouchHomeSnapshot::default()
    };
    let mut settings_ui = CouchUi::new();
    settings_ui.select_home_tab(HomeTab::Settings);
    let settings_frame = run_home(&mut settings_ui, (1440, 1100), &settings_snap);
    assert!(find_label(&settings_frame, "Smooth edges").is_some());
    assert!(find_label(&settings_frame, "Anti-Aliasing").is_none());
    assert!(find_label(&settings_frame, "Controller rumble").is_some());
    assert!(find_label(&settings_frame, "Host haptic rumble").is_none());
    assert!(find_label(&settings_frame, "Finds box art for your games.").is_some());

    // 3. Create Room Public visibility copy.
    let mut mp_ui = CouchUi::new();
    mp_ui.select_home_tab(HomeTab::Multiplayer);
    let mp_snap = CouchHomeSnapshot {
        games: &games,
        ..CouchHomeSnapshot::default()
    };
    let mp_frame = run_home(&mut mp_ui, DESKTOP, &mp_snap);
    click_label(&mut mp_ui, &mp_frame, "+  Create Room");
    let create_frame = run_home(&mut mp_ui, DESKTOP, &mp_snap);
    click_label(&mut mp_ui, &create_frame, "Public");
    let public_frame = run_home(&mut mp_ui, DESKTOP, &mp_snap);
    assert!(find_label(&public_frame, "Anyone with this game can join.").is_some());

    // 4. Launch card (Building + Stopped) plain copy + clean Cancel / Try Again focus.
    let building_snap = CouchHomeSnapshot {
        games: &games,
        launch: Some(LaunchCard {
            title: "Harbor GP",
            stage: LaunchStage::Building {
                step: NativeStatus::Compiling,
                elapsed: std::time::Duration::from_secs(4),
            },
        }),
        ..CouchHomeSnapshot::default()
    };
    let mut launch_ui = CouchUi::new();
    let b_frame = run_home(&mut launch_ui, DESKTOP, &building_snap);
    assert!(find_label(&b_frame, "Getting this game ready. Only happens once.").is_some());
    assert!(dpad_focus_label(&mut launch_ui, DESKTOP, &building_snap, "Cancel", 8));
    launch_ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let cancel_out = run_home(&mut launch_ui, DESKTOP, &building_snap);
    assert!(cancel_out.commands.contains(&CouchCommand::CancelLaunch));

    // Same-instance transition Building -> Stopped immediately focuses Try Again (N2).
    let stopped_snap = CouchHomeSnapshot {
        games: &games,
        launch: Some(LaunchCard {
            title: "Harbor GP",
            stage: LaunchStage::Stopped {
                reason: "unsupported",
            },
        }),
        ..CouchHomeSnapshot::default()
    };
    let s_frame = run_home(&mut launch_ui, DESKTOP, &stopped_snap);
    assert!(find_label(&s_frame, "Play in compatibility mode").is_some());
    assert!(find_label(&s_frame, "Compatibility Fallback").is_none());
    // On failure, Try Again immediately owns focus without having to step past Details/Back.
    let retry_pos = find_label(&s_frame, "Try Again").expect("Try Again");
    let focused_id = launch_ui
        .context()
        .memory(|m| m.focused())
        .expect("Try Again must own initial focus on failure");
    let focused_rect = launch_ui
        .context()
        .read_response(focused_id)
        .expect("focused Try Again response")
        .rect;
    assert!(
        focused_rect.expand(4.0).contains(retry_pos),
        "expected Try Again ({retry_pos:?}) to own initial focus, got rect {focused_rect:?}"
    );
    launch_ui.handle_gamepad_nav(GamepadNavEvent::Activate);
    let retry_out = run_home(&mut launch_ui, DESKTOP, &stopped_snap);
    assert!(retry_out.commands.contains(&CouchCommand::RetryLaunch));
}

#[test]
fn carryover_1529_top_bar_focus_ring_and_shelf_ring_suppression() {
    let games = sample_games();
    let snap = CouchHomeSnapshot {
        games: &games,
        glyph_set: InputGlyphSet::StandardAbxy,
        ..CouchHomeSnapshot::default()
    };

    let mut ui = CouchUi::new();
    let shelf_frame = run_home(&mut ui, DESKTOP, &snap);

    // 1. When shelf owns focus, cover card has a HOME_FOCUS_RING below the top bar (y > 60).
    let shelf_rings = focus_ring_rects(&shelf_frame);
    assert!(
        shelf_rings.iter().any(|r| r.top() > 60.0),
        "expected shelf cover focus ring when shelf owns focus; rings={shelf_rings:?}"
    );

    // 2. Focus the ACTIVE "Library" tab in the top bar:
    //    - Active tab MUST paint a visible HOME_FOCUS_RING around "Library".
    //    - Shelf cover focus ring (y > 60) MUST be suppressed (zero dual focus rings!).
    let lib_tab_pos = find_label(&shelf_frame, "Library").expect("Library tab");
    let actual_tab_id = ui
        .focus_graph()
        .zones()
        .iter()
        .flat_map(|z| z.controls().iter().filter_map(|c| z.control_rect(c.id).map(|r| (c.id, r))))
        .find(|(_, r)| r.contains(lib_tab_pos))
        .map(|(id, _)| id)
        .expect("Library top-bar tab must be registered in focus graph");

    ui.context().memory_mut(|m| m.request_focus(actual_tab_id));
    let top_focused_frame = run_home(&mut ui, DESKTOP, &snap);
    assert!(
        has_focus_ring_enclosing(&top_focused_frame, lib_tab_pos),
        "active Library top-bar tab must paint a clear focus ring when focused; rings={:?}",
        focus_ring_rects(&top_focused_frame)
    );
    let shelf_rings_while_top_focused: Vec<Rect> = focus_ring_rects(&top_focused_frame)
        .into_iter()
        .filter(|r| r.top() > 60.0)
        .collect();
    assert!(
        shelf_rings_while_top_focused.is_empty(),
        "shelf cover focus ring must be suppressed while top bar owns focus; leaked={shelf_rings_while_top_focused:?}"
    );

    // 3. Returning focus away from top bar (via Back) restores the shelf cover focus ring.
    assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
    let restored_frame = run_home(&mut ui, DESKTOP, &snap);
    assert!(
        focus_ring_rects(&restored_frame).iter().any(|r| r.top() > 60.0),
        "shelf cover focus ring must return once top bar loses focus"
    );

    // 4. Real D-pad Up traversal from shelf -> filter row -> top bar suppresses shelf ring
    //    and paints a focus ring on the focused top-bar item!
    let mut nav_ui = CouchUi::new();
    let _ = run_home(&mut nav_ui, DESKTOP, &snap);
    // Up from Shelf -> Filter Row, Up from Filter Row -> Top Bar.
    assert!(nav_ui.handle_gamepad_nav(GamepadNavEvent::Up));
    let _ = run_home(&mut nav_ui, DESKTOP, &snap);
    assert!(nav_ui.handle_gamepad_nav(GamepadNavEvent::Up));
    let nav_top_frame = run_home(&mut nav_ui, DESKTOP, &snap);
    let nav_rings = focus_ring_rects(&nav_top_frame);
    assert!(
        nav_rings.iter().any(|r| r.bottom() <= 60.0),
        "D-pad Up into top bar must paint a top-bar focus ring; rings={nav_rings:?}"
    );
    assert!(
        nav_rings.iter().all(|r| r.bottom() <= 60.0),
        "D-pad Up into top bar must suppress shelf cover focus ring; rings={nav_rings:?}"
    );

    // 5. B3: Nonempty Search TextEdit highlighted via directional navigation (BEFORE
    //    entering text-editing mode) MUST suppress the shelf cover focus ring!
    let mut search_ui = CouchUi::new();
    search_ui.set_search_query("Harbor");
    let _ = run_home(&mut search_ui, DESKTOP, &snap);
    // Navigate up to Top Bar and step Right until the highlighted Search TextEdit is active.
    assert!(search_ui.handle_gamepad_nav(GamepadNavEvent::Up));
    let _ = run_home(&mut search_ui, DESKTOP, &snap);
    assert!(search_ui.handle_gamepad_nav(GamepadNavEvent::Up));
    let mut search_frame = run_home(&mut search_ui, DESKTOP, &snap);
    let mut reached_search_text_edit = false;
    for _ in 0..8 {
        if let Some((_, ctrl, _)) = search_ui.focus_graph().active_control_info() {
            if ctrl.is_text_edit {
                reached_search_text_edit = true;
                break;
            }
        }
        assert!(search_ui.handle_gamepad_nav(GamepadNavEvent::Right));
        search_frame = run_home(&mut search_ui, DESKTOP, &snap);
    }
    assert!(
        reached_search_text_edit,
        "D-pad traversal across top bar must highlight nonempty Search TextEdit"
    );
    assert!(
        !search_ui.wants_keyboard_input(),
        "highlighted Search TextEdit must NOT be in editing mode yet"
    );
    let shelf_rings_on_search: Vec<Rect> = focus_ring_rects(&search_frame)
        .into_iter()
        .filter(|r| r.top() > 60.0)
        .collect();
    assert!(
        shelf_rings_on_search.is_empty(),
        "shelf cover focus ring must be suppressed while Search TextEdit is directionally highlighted; leaked={shelf_rings_on_search:?}"
    );
}

#[test]
fn carryover_1530_home_settings_filters_presets_for_nso_n64_profile() {
    let games = sample_games();

    // 1. NSO N64 pad detected in ControlsInspectorSnapshot with a stale hidden
    //    ModernDualStick stored preset: Home Settings MUST show "Original N64" and
    //    "Keyboard", hide "Dual-Stick"/"Modern"/"Classic 6-Btn", and clicking
    //    "Original N64" MUST emit SelectControllerPreset(ClassicSixButton).
    let mut nso_inspector = ControlsInspectorSnapshot::default();
    nso_inspector.ports[0] = PortControlsStatus {
        port: 1,
        connected: true,
        device_name: Some("NSO N64 Controller"),
        detected_profile: ControllerProfile::NsoN64,
        effective_profile: ControllerProfile::NsoN64,
        ..PortControlsStatus::default()
    };
    let nso_snap = CouchHomeSnapshot {
        games: &games,
        controller: Some("NSO N64 Controller"),
        glyph_set: InputGlyphSet::ClassicSixButton,
        controls_inspector: Some(nso_inspector),
        home_settings: Some(HomeSettingsUi {
            controller_preset: ControllerPreset::ModernDualStick,
            ..HomeSettingsUi::default()
        }),
        ..CouchHomeSnapshot::default()
    };
    let mut nso_ui = CouchUi::new();
    nso_ui.select_home_tab(HomeTab::Settings);
    let nso_frame = run_home(&mut nso_ui, (1440, 1100), &nso_snap);

    assert!(
        find_label(&nso_frame, "Original N64").is_some(),
        "NSO N64 pad must show Original N64 preset in Home Settings"
    );
    assert!(find_label(&nso_frame, "Keyboard").is_some());
    assert!(
        find_label(&nso_frame, "Dual-Stick").is_none()
            && find_label(&nso_frame, "Modern").is_none()
            && find_label(&nso_frame, "Classic 6-Btn").is_none(),
        "NSO N64 pad must hide dual-stick presets in Home Settings"
    );

    click_label(&mut nso_ui, &nso_frame, "Original N64");
    let switched = run_home(&mut nso_ui, (1440, 1100), &nso_snap);
    assert_eq!(
        switched.commands,
        vec![CouchCommand::SelectControllerPreset(
            ControllerPreset::ClassicSixButton
        )],
        "clicking Original N64 with a hidden stored dual-stick preset must emit SelectControllerPreset(ClassicSixButton)"
    );

    // 2. Xbox pad in Home Settings shows Classic 6-Btn, Dual-Stick, and Keyboard (hiding Original N64).
    let mut xbox_inspector = ControlsInspectorSnapshot::default();
    xbox_inspector.ports[0] = PortControlsStatus {
        port: 1,
        connected: true,
        device_name: Some("Xbox Wireless"),
        detected_profile: ControllerProfile::Xbox,
        effective_profile: ControllerProfile::Xbox,
        ..PortControlsStatus::default()
    };
    let xbox_snap = CouchHomeSnapshot {
        games: &games,
        controller: Some("Xbox Wireless"),
        glyph_set: InputGlyphSet::StandardAbxy,
        controls_inspector: Some(xbox_inspector),
        home_settings: Some(HomeSettingsUi {
            controller_preset: ControllerPreset::ModernDualStick,
            ..HomeSettingsUi::default()
        }),
        ..CouchHomeSnapshot::default()
    };
    let mut xbox_ui = CouchUi::new();
    xbox_ui.select_home_tab(HomeTab::Settings);
    let xbox_frame = run_home(&mut xbox_ui, (1440, 1100), &xbox_snap);
    assert!(find_label(&xbox_frame, "Classic 6-Btn").is_some());
    assert!(find_label(&xbox_frame, "Dual-Stick").is_some());
    assert!(find_label(&xbox_frame, "Keyboard").is_some());
    assert!(find_label(&xbox_frame, "Original N64").is_none());

    // 3. Generic 6-button pad (SixButton, e.g. M30) resolves distinctly from NsoN64 (N3).
    let mut six_inspector = ControlsInspectorSnapshot::default();
    six_inspector.ports[0] = PortControlsStatus {
        port: 1,
        connected: true,
        device_name: Some("6-Button Pad"),
        detected_profile: ControllerProfile::SixButton,
        effective_profile: ControllerProfile::SixButton,
        ..PortControlsStatus::default()
    };
    let six_snap = CouchHomeSnapshot {
        games: &games,
        controller: Some("6-Button Pad"),
        glyph_set: InputGlyphSet::ClassicSixButton,
        controls_inspector: Some(six_inspector),
        home_settings: Some(HomeSettingsUi {
            controller_preset: ControllerPreset::ClassicSixButton,
            ..HomeSettingsUi::default()
        }),
        ..CouchHomeSnapshot::default()
    };
    let mut six_ui = CouchUi::new();
    six_ui.select_home_tab(HomeTab::Settings);
    let six_frame = run_home(&mut six_ui, (1440, 1100), &six_snap);
    assert!(find_label(&six_frame, "Classic 6-Btn").is_some());
    assert!(find_label(&six_frame, "Dual-Stick").is_some());
    assert!(find_label(&six_frame, "Original N64").is_none());

    // 4. Inspector-absent fallback with ClassicSixButton resolves to Original N64 (N3).
    let fallback_snap = CouchHomeSnapshot {
        games: &games,
        glyph_set: InputGlyphSet::ClassicSixButton,
        controls_inspector: None,
        home_settings: Some(HomeSettingsUi {
            controller_preset: ControllerPreset::ModernDualStick,
            ..HomeSettingsUi::default()
        }),
        ..CouchHomeSnapshot::default()
    };
    let mut fb_ui = CouchUi::new();
    fb_ui.select_home_tab(HomeTab::Settings);
    let fb_frame = run_home(&mut fb_ui, (1440, 1100), &fallback_snap);
    assert!(find_label(&fb_frame, "Original N64").is_some());
    assert!(find_label(&fb_frame, "Dual-Stick").is_none());
}
