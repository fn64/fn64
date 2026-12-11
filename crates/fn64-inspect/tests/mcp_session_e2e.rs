//! End-to-end tests proving AI agents can drive `fn64-inspect` over MCP /
//! JSON-RPC 2.0 to step live sessions, interactively diff RDRAM, run symbol
//! and function call censuses, discover projection/HUD hooks, and synthesize
//! `TitlePlugin` profiles.

use fn64_inspect::{
    diff_rdram_snapshots, CallEventRecord, DiffPredicate, InspectError, InspectSession,
    LiveGuestState, LiveSessionBackend, McpServer, ProjectionCallRecord, RdramDiffQuery,
    RdramLayout, ScanValueType, SessionBundleFrame, SessionBundleManifest, StaticSnapshotBackend,
    SymbolEntry, CALL_CENSUS_DIFF_SCHEMA_V1, CALL_CENSUS_SCHEMA_V1, DL_DUMP_SCHEMA_V1,
    JSONRPC_DOMAIN_ERROR, JSONRPC_INVALID_PARAMS, JSONRPC_INVALID_REQUEST,
    JSONRPC_METHOD_NOT_FOUND, JSONRPC_PARSE_ERROR, JSONRPC_RESOURCE_NOT_FOUND,
    MCP_PROTOCOL_VERSION_2024, MCP_PROTOCOL_VERSION_2025, RDRAM_DIFF_SCHEMA_V1,
    SCAN_HOOKS_SCHEMA_V1, SESSION_BUNDLE_SCHEMA_V1, TITLE_PROFILE_DRAFT_SCHEMA_V1,
    TMEM_DUMP_SCHEMA_V1, WATCH_SNAPSHOT_DIFF_SCHEMA_V1,
};
use fn64_runtime::{RdramAddr, RdramViewMut};
use serde_json::{json, Value};
use std::io::{BufReader, Cursor, Write};
use std::process::{Command, Stdio};

const BTN_START: u16 = 0x1000;
const BTN_A: u16 = 0x8000;

// Clearly synthetic guest addresses (zero real-title addresses).
const ADDR_SCENE_ID: u32 = 0x0001_0000;
const ADDR_AUDIO_TRACK: u32 = 0x0001_0004;
const ADDR_P1_HEALTH: u32 = 0x0001_0010;
const ADDR_MATCH_TIMER: u32 = 0x0001_0014;
const ADDR_DECOY_COUNTER: u32 = 0x0001_0018;
const ADDR_CAMERA_FOV: u32 = 0x0001_0020;

const ADDR_PERSP_MTX: u32 = 0x0006_2000;
const ADDR_TEXTURE: u32 = 0x0006_4000;
const ADDR_ROOT_DL: u32 = 0x0007_0000;
const ADDR_CLOCK_DL_BASE: u32 = 0x0008_0000;
const ADDR_METER_MTX_BASE: u32 = 0x0009_0000;

const FN_CONT_READ: u32 = 0x8001_1000;
const FN_MENU_TICK: u32 = 0x8001_2000;
const FN_MATCH_CAM: u32 = 0x8001_4000;
const FN_MINIMAP_CAM: u32 = 0x8001_4800;
const FN_RENDER_HUD: u32 = 0x8002_4000;
const FN_AUDIO_SELECT: u32 = 0x8002_8000;
const FN_PERSP_BUILD: u32 = 0x8004_1200;

const RA_MATCH_CAM_PERSP: u32 = FN_MATCH_CAM + 0x20;
const RA_MINIMAP_CAM_PERSP: u32 = FN_MINIMAP_CAM + 0x14;

fn write_cmd(view: &mut RdramViewMut<'_>, phys: u32, w0: u32, w1: u32) {
    view.write_u32(RdramAddr::from_offset(phys), w0);
    view.write_u32(RdramAddr::from_offset(phys + 4), w1);
}

fn write_s15_16_matrix(view: &mut RdramViewMut<'_>, phys: u32, elems: [i32; 16]) {
    for pair in 0..8u32 {
        let a = elems[(pair * 2) as usize] as u32;
        let b = elems[(pair * 2 + 1) as usize] as u32;
        let int_word = (a & 0xFFFF_0000) | ((b >> 16) & 0xFFFF);
        let frac_word = ((a & 0xFFFF) << 16) | (b & 0xFFFF);
        view.write_u32(RdramAddr::from_offset(phys + pair * 4), int_word);
        view.write_u32(RdramAddr::from_offset(phys + 32 + pair * 4), frac_word);
    }
}

fn populate_match_scene(rdram: &mut [u8]) {
    let mut view = RdramViewMut::from_storage(rdram);
    const ONE: i32 = 1 << 16;

    // 4:3 perspective projection matrix at ADDR_PERSP_MTX.
    let f_y = (2.414_213_5f32 * (ONE as f32)).round() as i32;
    let f_x = ((2.414_213_5f32 / (4.0 / 3.0)) * (ONE as f32)).round() as i32;
    write_s15_16_matrix(
        &mut view,
        ADDR_PERSP_MTX,
        [
            f_x,
            0,
            0,
            0,
            0,
            f_y,
            0,
            0,
            0,
            0,
            -ONE,
            -ONE,
            0,
            0,
            -2 * ONE,
            0,
        ],
    );

    // 4x4 RGBA16 texture at ADDR_TEXTURE.
    for i in 0..8u32 {
        view.write_u32(RdramAddr::from_offset(ADDR_TEXTURE + i * 4), 0xF801_07C1);
    }

    // 3 HUD clock texrect sub-display-lists (4 commands each = 12 child commands).
    let clock_x: [u32; 3] = [212, 228, 244];
    let mut clock_dls = [0u32; 3];
    for (i, &x) in clock_x.iter().enumerate() {
        let dl_base = ADDR_CLOCK_DL_BASE + (i as u32) * 0x100;
        clock_dls[i] = dl_base;
        let ulx_q = x * 4;
        let lrx_q = ulx_q + 64;
        let uly_q = 0x340u32;
        let lry_q = 0x380u32;
        write_cmd(
            &mut view,
            dl_base,
            0xE400_0000 | (lrx_q << 12) | lry_q,
            (ulx_q << 12) | uly_q,
        );
        write_cmd(&mut view, dl_base + 8, 0xE100_0000, 0xFFF0_FFF0);
        write_cmd(&mut view, dl_base + 16, 0xF100_0000, 0x0400_0400);
        write_cmd(&mut view, dl_base + 24, 0xDF00_0000, 0);
    }

    // 2 orthographic HUD meter matrices (480x240, tx=-1, ty=1).
    let mut meter_mtx = [0u32; 2];
    for (i, slot) in meter_mtx.iter_mut().enumerate() {
        let addr = ADDR_METER_MTX_BASE + (i as u32) * 0x80;
        *slot = addr;
        write_s15_16_matrix(
            &mut view,
            addr,
            [
                2 * ONE / 480,
                0,
                0,
                0,
                0,
                -2 * ONE / 240,
                0,
                0,
                0,
                0,
                ONE,
                0,
                -ONE,
                ONE,
                0,
                ONE,
            ],
        );
    }

    // Root F3DEX2 display list: 3 texture load cmds + 1 persp G_MTX + 3 G_DL
    // (+ 12 child cmds) + 2 ortho G_MTX + RDPFULLSYNC + ENDDL = 23 total cmds.
    let mut cur = ADDR_ROOT_DL;
    write_cmd(
        &mut view,
        cur,
        (0xFDu32 << 24) | (2 << 19) | 3,
        ADDR_TEXTURE,
    );
    cur += 8;
    write_cmd(&mut view, cur, (0xF5u32 << 24) | (2 << 19) | (1 << 9), 0);
    cur += 8;
    write_cmd(&mut view, cur, 0xF4u32 << 24, ((3 << 2) << 12) | (3 << 2));
    cur += 8;
    write_cmd(&mut view, cur, 0xDC38_000E, 0x8000_0000 | ADDR_PERSP_MTX);
    cur += 8;
    for child in clock_dls {
        write_cmd(&mut view, cur, 0xDE00_0000, child);
        cur += 8;
    }
    for mtx in meter_mtx {
        write_cmd(&mut view, cur, 0xDC38_000E, mtx);
        cur += 8;
    }
    write_cmd(&mut view, cur, 0xE900_0000, 0);
    cur += 8;
    write_cmd(&mut view, cur, 0xDF00_0000, 0);
}

fn synthetic_symbols() -> Vec<SymbolEntry> {
    vec![
        SymbolEntry {
            vram: FN_CONT_READ,
            size: Some(0x100),
            name: "osContGetReadData".to_owned(),
            section: Some(".text".to_owned()),
        },
        SymbolEntry {
            vram: FN_MENU_TICK,
            size: Some(0x100),
            name: "menu_tick".to_owned(),
            section: Some(".text".to_owned()),
        },
        SymbolEntry {
            vram: FN_MATCH_CAM,
            size: Some(0x100),
            name: "match_camera_update".to_owned(),
            section: Some(".text".to_owned()),
        },
        SymbolEntry {
            vram: FN_MINIMAP_CAM,
            size: Some(0x80),
            name: "minimap_camera_update".to_owned(),
            section: Some(".text".to_owned()),
        },
        SymbolEntry {
            vram: FN_RENDER_HUD,
            size: Some(0x120),
            name: "render_hud".to_owned(),
            section: Some(".text".to_owned()),
        },
        SymbolEntry {
            vram: FN_AUDIO_SELECT,
            size: Some(0x80),
            name: "audio_select_track".to_owned(),
            section: Some(".text".to_owned()),
        },
        SymbolEntry {
            vram: FN_PERSP_BUILD,
            size: Some(0x180),
            name: "guPerspectiveF".to_owned(),
            section: Some(".text".to_owned()),
        },
    ]
}

fn build_synthetic_live_server() -> McpServer {
    let mut rdram = vec![0u8; 0x0010_0000];
    {
        let mut view = RdramViewMut::from_storage(&mut rdram);
        view.write_u8(RdramAddr::from_offset(ADDR_SCENE_ID), 0); // menu
        view.write_u16(RdramAddr::from_offset(ADDR_AUDIO_TRACK), 1); // menu theme
        view.write_u16(RdramAddr::from_offset(ADDR_P1_HEALTH), 100);
        view.write_u16(RdramAddr::from_offset(ADDR_MATCH_TIMER), 180);
        view.write_u16(RdramAddr::from_offset(ADDR_DECOY_COUNTER), 500);
        view.write_u32(RdramAddr::from_offset(ADDR_CAMERA_FOV), 45.0f32.to_bits());
    }

    let initial = LiveGuestState {
        rdram,
        dl_roots: Vec::new(),
        projection_calls: Vec::new(),
        call_events: Vec::new(),
        symbols: synthetic_symbols(),
    };

    let mut in_match = false;
    let mut p1_health: u16 = 100;
    let mut match_timer: u16 = 180;
    let mut decoy_counter: u16 = 500;

    let backend = LiveSessionBackend::new(
        "synthetic-arena-64",
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned()),
        RdramLayout::WordNative,
        initial,
        move |frame, pads, state| {
            state.call_events.push(CallEventRecord {
                callee_vram: FN_CONT_READ,
                caller_vram: FN_MENU_TICK + 0x20,
                frame,
                arg0: Some(0x8001_0100),
                arg1: None,
                arg2: None,
                arg3: None,
                duration_cycles: Some(120),
            });

            if !in_match && (pads[0].buttons & BTN_START) != 0 {
                in_match = true;
                populate_match_scene(&mut state.rdram);
                state.dl_roots = vec![ADDR_ROOT_DL];
                let mut view = RdramViewMut::from_storage(&mut state.rdram);
                view.write_u8(RdramAddr::from_offset(ADDR_SCENE_ID), 2);
                view.write_u16(RdramAddr::from_offset(ADDR_AUDIO_TRACK), 7);
                state.call_events.push(CallEventRecord {
                    callee_vram: FN_AUDIO_SELECT,
                    caller_vram: FN_MATCH_CAM + 0x10,
                    frame,
                    arg0: Some(7),
                    arg1: None,
                    arg2: None,
                    arg3: None,
                    duration_cycles: Some(80),
                });
            }

            if !in_match {
                state.call_events.push(CallEventRecord {
                    callee_vram: FN_MENU_TICK,
                    caller_vram: FN_MENU_TICK + 0x40,
                    frame,
                    arg0: None,
                    arg1: None,
                    arg2: None,
                    arg3: None,
                    duration_cycles: Some(300),
                });
                return Ok(());
            }

            // Active match frame: timer and decoy always tick down; P1 health
            // only decreases when BTN_A is held.
            match_timer = match_timer.saturating_sub(1);
            decoy_counter = decoy_counter.saturating_sub(2);
            if (pads[0].buttons & BTN_A) != 0 {
                p1_health = p1_health.saturating_sub(15);
            }
            {
                let mut view = RdramViewMut::from_storage(&mut state.rdram);
                view.write_u16(RdramAddr::from_offset(ADDR_P1_HEALTH), p1_health);
                view.write_u16(RdramAddr::from_offset(ADDR_MATCH_TIMER), match_timer);
                view.write_u16(RdramAddr::from_offset(ADDR_DECOY_COUNTER), decoy_counter);
            }

            let four_three = (4.0f32 / 3.0).to_bits();
            state.projection_calls.push(ProjectionCallRecord {
                callee_vram: FN_PERSP_BUILD,
                return_address: RA_MATCH_CAM_PERSP,
                arg0_dest_vram: 0x8000_0000 | ADDR_PERSP_MTX,
                aspect_bits: four_three,
            });
            state.projection_calls.push(ProjectionCallRecord {
                callee_vram: FN_PERSP_BUILD,
                return_address: RA_MINIMAP_CAM_PERSP,
                arg0_dest_vram: 0x8000_0000 | ADDR_PERSP_MTX,
                aspect_bits: 1.5f32.to_bits(),
            });
            state.call_events.push(CallEventRecord {
                callee_vram: FN_PERSP_BUILD,
                caller_vram: RA_MATCH_CAM_PERSP,
                frame,
                arg0: Some(0x8000_0000 | ADDR_PERSP_MTX),
                arg1: None,
                arg2: None,
                arg3: Some(four_three),
                duration_cycles: Some(500),
            });
            state.call_events.push(CallEventRecord {
                callee_vram: FN_RENDER_HUD,
                caller_vram: FN_MATCH_CAM + 0x40,
                frame,
                arg0: Some(0x8000_0000 | ADDR_CLOCK_DL_BASE),
                arg1: None,
                arg2: None,
                arg3: None,
                duration_cycles: Some(420),
            });
            Ok(())
        },
    )
    .expect("build live session backend");

    McpServer::new(InspectSession::new(Box::new(backend)))
}

fn call_mcp_tool(server: &mut McpServer, id: u64, name: &str, arguments: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments
        }
    });
    let raw = server
        .handle_raw_message(&req.to_string())
        .expect("tools/call must emit response");
    let resp: Value = serde_json::from_str(&raw).expect("valid json response");
    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], id);
    assert!(
        resp.get("error").is_none(),
        "unexpected JSON-RPC error for `{name}`: {resp}"
    );
    assert_eq!(
        resp["result"]["isError"], false,
        "unexpected tool domain error for `{name}`: {resp}"
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    let parsed_text: Value = serde_json::from_str(text).expect("tool text is valid json");
    assert_eq!(parsed_text, resp["result"]["structuredContent"]);
    resp["result"]["structuredContent"].clone()
}

#[test]
fn agent_drives_live_mcp_session_to_discover_hooks_and_author_title_profile() {
    let mut server = build_synthetic_live_server();

    // 1. MCP initialize handshake + initialized notification (no reply).
    let init_raw = server
        .handle_raw_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": MCP_PROTOCOL_VERSION_2025,
                    "clientInfo": { "name": "test-agent", "version": "1.0" },
                    "capabilities": {}
                }
            })
            .to_string(),
        )
        .unwrap();
    let init_resp: Value = serde_json::from_str(&init_raw).unwrap();
    assert_eq!(
        init_resp["result"]["protocolVersion"],
        MCP_PROTOCOL_VERSION_2025
    );
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "fn64-inspect");

    assert!(server
        .handle_raw_message(
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            })
            .to_string(),
        )
        .is_none());

    // 2. Discover all 20 tools.
    let tools_raw = server
        .handle_raw_message(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string(),
        )
        .unwrap();
    let tools_resp: Value = serde_json::from_str(&tools_raw).unwrap();
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 20);
    assert!(tools.iter().any(|t| t["name"] == "rdram_diff"));
    assert!(tools.iter().any(|t| t["name"] == "candidate_set_list"));
    assert!(tools.iter().any(|t| t["name"] == "candidate_set_drop"));
    assert!(tools.iter().any(|t| t["name"] == "call_census_diff"));
    assert!(tools.iter().any(|t| t["name"] == "draft_title_profile"));

    // 3. Step menu frames and capture baseline snapshot.
    let status = call_mcp_tool(&mut server, 3, "session_status", json!({}));
    assert_eq!(status["title_id"], "synthetic-arena-64");
    assert_eq!(status["steppable"], true);
    assert_eq!(status["input_driven"], true);
    assert_eq!(status["frame"], 0);

    let step_menu = call_mcp_tool(
        &mut server,
        4,
        "step_frames",
        json!({ "frames": 3, "capture_snapshot_id": "menu" }),
    );
    assert_eq!(step_menu["status"]["frame"], 3);
    assert_eq!(step_menu["snapshot"]["id"], "menu");

    // 4. Press Start to enter gameplay and capture `match_t0`.
    call_mcp_tool(
        &mut server,
        5,
        "set_pad_input",
        json!({ "port": 0, "buttons": BTN_START }),
    );
    let step_match = call_mcp_tool(
        &mut server,
        6,
        "step_frames",
        json!({ "frames": 2, "capture_snapshot_id": "match_t0" }),
    );
    assert_eq!(step_match["status"]["frame"], 5);

    // 5. Press A to trigger P1 damage and capture `match_t1`.
    call_mcp_tool(
        &mut server,
        7,
        "set_pad_input",
        json!({ "port": 0, "buttons": BTN_A }),
    );
    call_mcp_tool(
        &mut server,
        8,
        "step_frames",
        json!({ "frames": 1, "capture_snapshot_id": "match_t1" }),
    );

    // 6. Interactive RDRAM diff pass 1: find all decreased u16s -> saves candidate set.
    let diff1 = call_mcp_tool(
        &mut server,
        9,
        "rdram_diff",
        json!({
            "before_snapshot_id": "match_t0",
            "after_snapshot_id": "match_t1",
            "start_addr": "0x80010000",
            "len": 0x100,
            "value_type": "u16",
            "predicate": { "kind": "decreased" },
            "save_candidate_set_id": "hp_candidates"
        }),
    );
    assert_eq!(diff1["schema"], RDRAM_DIFF_SCHEMA_V1);
    assert_eq!(diff1["total_matches"], 3); // health, timer, decoy
    assert_eq!(diff1["candidate_set_id"], "hp_candidates");
    assert_eq!(diff1["candidate_set_count"], 3);

    // 7. Release A and step 2 frames -> timer & decoy keep decreasing, P1 health stays constant.
    call_mcp_tool(
        &mut server,
        10,
        "set_pad_input",
        json!({ "port": 0, "buttons": 0 }),
    );
    call_mcp_tool(
        &mut server,
        11,
        "step_frames",
        json!({ "frames": 2, "capture_snapshot_id": "match_t2" }),
    );

    // 8. Interactive RDRAM diff pass 2: refine `hp_candidates` with `unchanged` -> isolates P1 health.
    let diff2 = call_mcp_tool(
        &mut server,
        12,
        "rdram_diff",
        json!({
            "before_snapshot_id": "match_t1",
            "after_snapshot_id": "match_t2",
            "value_type": "u16",
            "predicate": { "kind": "unchanged" },
            "refine_candidate_set_id": "hp_candidates",
            "save_candidate_set_id": "hp_exact"
        }),
    );
    assert_eq!(diff2["total_matches"], 1);
    assert_eq!(diff2["matches"][0]["addr_hex"], "0x80010010");
    assert_eq!(diff2["matches"][0]["after_value"], 85.0);

    // Verify candidate set management tools.
    let csets = call_mcp_tool(&mut server, 120, "candidate_set_list", json!({}));
    assert_eq!(csets["candidate_sets"].as_array().unwrap().len(), 2);
    call_mcp_tool(
        &mut server,
        121,
        "candidate_set_drop",
        json!({ "id": "hp_candidates" }),
    );

    // 9. Locate float camera FOV via `in-range`.
    let fov_scan = call_mcp_tool(
        &mut server,
        13,
        "rdram_diff",
        json!({
            "before_snapshot_id": "match_t0",
            "after_snapshot_id": "match_t2",
            "start_addr": "0x80010000",
            "len": 0x100,
            "value_type": "f32",
            "predicate": { "kind": "in-range", "min": 44.5, "max": 45.5 }
        }),
    );
    assert_eq!(fov_scan["total_matches"], 1);
    assert_eq!(fov_scan["matches"][0]["addr_hex"], "0x80010020");

    // 10. Register labeled RDRAM watches and diff watch snapshots.
    call_mcp_tool(
        &mut server,
        14,
        "watch_add",
        json!({
            "label": "p1_health",
            "addr": "0x80010010",
            "len": 2,
            "value_type": "u16",
            "role": "rich-presence"
        }),
    );
    call_mcp_tool(
        &mut server,
        15,
        "watch_add",
        json!({
            "label": "audio_track",
            "addr": "0x80010004",
            "len": 2,
            "value_type": "u16",
            "role": "audio-track"
        }),
    );
    call_mcp_tool(
        &mut server,
        16,
        "watch_add",
        json!({
            "label": "camera_fov",
            "addr": "0x80010020",
            "len": 4,
            "value_type": "f32",
            "role": "camera"
        }),
    );
    let watch_diff = call_mcp_tool(
        &mut server,
        17,
        "watch_snapshot_diff",
        json!({
            "before_snapshot_id": "match_t0",
            "after_snapshot_id": "match_t1"
        }),
    );
    assert_eq!(watch_diff["schema"], WATCH_SNAPSHOT_DIFF_SCHEMA_V1);
    assert_eq!(watch_diff["changed_watch_count"], 1);
    let hp_entry = watch_diff["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["label"] == "p1_health")
        .unwrap();
    assert_eq!(hp_entry["before_value"], 100.0);
    assert_eq!(hp_entry["after_value"], 85.0);

    // 11. Symbol & function call census + differential menu-vs-match census.
    let census = call_mcp_tool(
        &mut server,
        18,
        "call_census",
        json!({
            "from_snapshot_id": "menu",
            "to_snapshot_id": "match_t2"
        }),
    );
    assert_eq!(census["schema"], CALL_CENSUS_SCHEMA_V1);
    let persp_fn = census["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["symbol"] == "guPerspectiveF")
        .expect("guPerspectiveF in call census");
    assert_eq!(
        persp_fn["callee_vram_hex"],
        format!("0x{FN_PERSP_BUILD:08x}")
    );
    assert_eq!(
        persp_fn["top_callers"][0]["symbol"],
        "match_camera_update+0x20"
    );
    assert!(persp_fn["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t == "projection-candidate"));

    let census_diff = call_mcp_tool(
        &mut server,
        19,
        "call_census_diff",
        json!({
            "before_to_snapshot_id": "menu",
            "after_from_snapshot_id": "menu",
            "after_to_snapshot_id": "match_t2"
        }),
    );
    assert_eq!(census_diff["schema"], CALL_CENSUS_DIFF_SCHEMA_V1);
    let added_syms: Vec<&str> = census_diff["added_functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["symbol"].as_str())
        .collect();
    assert!(added_syms.contains(&"guPerspectiveF"));
    assert!(added_syms.contains(&"render_hud"));
    assert!(added_syms.contains(&"audio_select_track"));
    let removed_syms: Vec<&str> = census_diff["removed_functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["symbol"].as_str())
        .collect();
    assert!(removed_syms.contains(&"menu_tick"));

    // 12. Display list (exact 23 commands), TMEM, and automated hook discovery.
    let dl = call_mcp_tool(
        &mut server,
        20,
        "dl_dump",
        json!({ "start_addr": format!("0x{ADDR_ROOT_DL:08x}") }),
    );
    assert_eq!(dl["schema"], DL_DUMP_SCHEMA_V1);
    assert_eq!(dl["command_count"], 23);

    let tmem = call_mcp_tool(
        &mut server,
        21,
        "tmem_dump",
        json!({ "start_addr": format!("0x{ADDR_ROOT_DL:08x}") }),
    );
    assert_eq!(tmem["schema"], TMEM_DUMP_SCHEMA_V1);
    assert_eq!(tmem["texture_count"], 1);
    assert_eq!(tmem["textures"][0]["format"], "RGBA");

    let hooks = call_mcp_tool(&mut server, 22, "scan_hooks", json!({}));
    assert_eq!(hooks["schema"], SCAN_HOOKS_SCHEMA_V1);
    assert_eq!(hooks["projection_builders"].as_array().unwrap().len(), 1);
    assert_eq!(
        hooks["projection_builders"][0]["callee_vram_hex"],
        format!("0x{FN_PERSP_BUILD:08x}")
    );
    assert_eq!(
        hooks["projection_builders"][0]["fixed_four_three_callers_hex"],
        json!([format!("0x{RA_MATCH_CAM_PERSP:08x}")])
    );
    assert_eq!(hooks["hud_texrect_clusters"][0]["count"], 3);
    assert_eq!(
        hooks["orthographic_hud_matrices"].as_array().unwrap().len(),
        2
    );

    // 13. Synthesize TitlePlugin profile draft aligned with fn64-shell keys & hooks.
    let draft = call_mcp_tool(&mut server, 23, "draft_title_profile", json!({}));
    assert_eq!(draft["schema"], TITLE_PROFILE_DRAFT_SCHEMA_V1);
    assert_eq!(draft["title_id"], "synthetic-arena-64");
    assert_eq!(draft["projection_hooks"].as_array().unwrap().len(), 1);
    assert_eq!(draft["hud_anchors"].as_array().unwrap().len(), 1);
    assert_eq!(draft["hud_anchors"][0]["cluster_count"], 3);
    assert_eq!(draft["watched_addresses"].as_array().unwrap().len(), 3);
    let rec_keys: Vec<&str> = draft["recommended_settings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["key"].as_str())
        .collect();
    assert_eq!(rec_keys, vec!["camera", "hud-anchor"]);
    let rec_hooks: Vec<&str> = draft["recommended_hooks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["trait_method"].as_str())
        .collect();
    assert_eq!(rec_hooks, vec!["rich_presence_hook", "audio_pack_hook"]);
    let scaffold = draft["rust_scaffold"].as_str().unwrap();
    assert!(scaffold.contains(&format!(
        "PROJECTION_BUILDER_0_VRAM: u32 = 0x{FN_PERSP_BUILD:08x};"
    )));
    assert!(scaffold.contains("WATCH_P1_HEALTH_VRAM: u32 = 0x80010010;"));
    assert!(scaffold.contains("WATCH_AUDIO_TRACK_VRAM: u32 = 0x80010004;"));
    assert!(scaffold.contains("WIDESCREEN_CAMERA_SETTINGS[0]"));
    assert!(scaffold.contains("GUEST_HUD_ANCHOR_SETTING"));
    assert!(scaffold.contains("impl TitlePlugin for SyntheticArena64Plugin"));

    let res_raw = server
        .handle_raw_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 24,
                "method": "resources/read",
                "params": { "uri": "fn64://session/profile-draft" }
            })
            .to_string(),
        )
        .unwrap();
    let res_resp: Value = serde_json::from_str(&res_raw).unwrap();
    let res_draft: Value =
        serde_json::from_str(res_resp["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(res_draft, draft);
}

#[test]
fn cli_serve_binary_drives_session_bundle_over_stdio_mcp_and_direct_jsonrpc() {
    let dir = tempfile::tempdir().unwrap();

    let mut rdram0 = vec![0u8; 0x0010_0000];
    {
        let mut view = RdramViewMut::from_storage(&mut rdram0);
        view.write_u16(RdramAddr::from_offset(ADDR_P1_HEALTH), 100);
    }
    let mut rdram1 = rdram0.clone();
    populate_match_scene(&mut rdram1);
    {
        let mut view = RdramViewMut::from_storage(&mut rdram1);
        view.write_u16(RdramAddr::from_offset(ADDR_P1_HEALTH), 60);
    }

    std::fs::write(dir.path().join("f0.bin"), &rdram0).unwrap();
    std::fs::write(dir.path().join("f1.bin"), &rdram1).unwrap();

    let manifest = SessionBundleManifest {
        schema: SESSION_BUNDLE_SCHEMA_V1.to_owned(),
        title_id: "bundle-test".to_owned(),
        rom_sha256_hex: None,
        layout: RdramLayout::WordNative,
        symbols: synthetic_symbols(),
        frames: vec![
            SessionBundleFrame {
                frame: 0,
                rdram_path: "f0.bin".to_owned(),
                dl_roots: vec![],
                call_events: vec![CallEventRecord {
                    callee_vram: FN_MENU_TICK,
                    caller_vram: FN_MENU_TICK + 0x40,
                    frame: 0,
                    arg0: None,
                    arg1: None,
                    arg2: None,
                    arg3: None,
                    duration_cycles: None,
                }],
                projection_calls: vec![],
            },
            SessionBundleFrame {
                frame: 1,
                rdram_path: "f1.bin".to_owned(),
                dl_roots: vec![format!("0x{ADDR_ROOT_DL:08x}")],
                call_events: vec![CallEventRecord {
                    callee_vram: FN_PERSP_BUILD,
                    caller_vram: RA_MATCH_CAM_PERSP,
                    frame: 1,
                    arg0: Some(0x8000_0000 | ADDR_PERSP_MTX),
                    arg1: None,
                    arg2: None,
                    arg3: Some((4.0f32 / 3.0).to_bits()),
                    duration_cycles: Some(500),
                }],
                projection_calls: vec![ProjectionCallRecord {
                    callee_vram: FN_PERSP_BUILD,
                    return_address: RA_MATCH_CAM_PERSP,
                    arg0_dest_vram: 0x8000_0000 | ADDR_PERSP_MTX,
                    aspect_bits: (4.0f32 / 3.0).to_bits(),
                }],
            },
        ],
    };
    let manifest_path = dir.path().join("session.json");
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_fn64-inspect"))
        .args(["serve", "--session", manifest_path.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fn64-inspect serve");

    let requests = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": MCP_PROTOCOL_VERSION_2024, "capabilities": {}, "clientInfo": {"name":"test-agent","version":"1.0"} } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "snapshot_capture", "arguments": { "id": "f0" } } }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "step_frames", "arguments": { "frames": 1, "capture_snapshot_id": "f1" } } }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "rdram_diff", "arguments": { "before_snapshot_id": "f0", "after_snapshot_id": "f1", "start_addr": "0x80010000", "len": 0x40, "value_type": "u16", "predicate": { "kind": "delta", "delta": -40.0 } } } }),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "fn64/session_status", "params": {} }),
        json!({ "jsonrpc": "2.0", "id": 6, "method": "fn64/draft_title_profile", "params": {} }),
        json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": "set_pad_input", "arguments": { "port": 0, "buttons": 1 } } }),
    ];

    {
        let stdin = child.stdin.as_mut().expect("child stdin");
        for req in &requests {
            writeln!(stdin, "{req}").unwrap();
        }
    }
    drop(child.stdin.take());

    let output = child.wait_with_output().expect("wait fn64-inspect serve");
    assert!(
        output.status.success(),
        "fn64-inspect serve exited non-zero: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid json line"))
        .collect();
    // 8 messages sent, 1 notification => exactly 7 responses.
    assert_eq!(lines.len(), 7);
    assert_eq!(lines[0]["id"], 1);
    assert_eq!(
        lines[0]["result"]["protocolVersion"],
        MCP_PROTOCOL_VERSION_2024
    );
    assert_eq!(lines[3]["id"], 4);
    assert_eq!(lines[3]["result"]["structuredContent"]["total_matches"], 1);
    assert_eq!(
        lines[3]["result"]["structuredContent"]["matches"][0]["addr_hex"],
        "0x80010010"
    );
    assert_eq!(lines[4]["id"], 5);
    assert_eq!(lines[4]["result"]["frame"], 1);
    assert_eq!(lines[4]["result"]["input_driven"], false);
    assert_eq!(lines[5]["id"], 6);
    assert_eq!(lines[5]["result"]["schema"], TITLE_PROFILE_DRAFT_SCHEMA_V1);
    assert_eq!(
        lines[5]["result"]["projection_hooks"][0]["callee_vram_hex"],
        format!("0x{FN_PERSP_BUILD:08x}")
    );
    // Bundle session rejects pad injection loudly.
    assert_eq!(lines[6]["id"], 7);
    assert_eq!(lines[6]["result"]["isError"], true);
}

#[test]
fn traversal_tools_report_unresolved_calls_and_branches() {
    for command in [0xde00_0000, 0xde01_0000] {
        let mut mem = vec![0; 24];
        let mut view = RdramViewMut::from_storage(&mut mem);
        write_cmd(&mut view, 8, command, 0x0100_0010);
        write_cmd(&mut view, 16, 0xdf00_0000, 0);
        let backend = StaticSnapshotBackend::new(
            "unresolved-child",
            None,
            RdramLayout::WordNative,
            mem,
            vec![8],
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        let mut server = McpServer::new(InspectSession::new(Box::new(backend)));
        for (tool, args) in [
            ("dl_dump", json!({"start_addr": 8})),
            ("scan_hooks", json!({})),
        ] {
            let req = json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            });
            let raw = server.handle_raw_message(&req.to_string()).unwrap();
            let reply: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(reply["result"]["isError"], true, "{tool}: {raw}");
            let error = reply["result"]["structuredContent"]["error"]
                .as_str()
                .unwrap();
            assert!(
                error.contains("G_DL")
                    && error.contains("0x00000008")
                    && error.contains("0x01000010"),
                "{error}"
            );
        }
    }
}

#[test]
fn content_length_batches_strict_args_and_loud_errors_behave_per_spec() {
    let backend = StaticSnapshotBackend::new(
        "static-check",
        None,
        RdramLayout::WordNative,
        vec![0u8; 0x1000],
        vec![],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let mut server = McpServer::new(InspectSession::new(Box::new(backend)).with_max_snapshots(1));

    // 1. Content-Length framing with Content-Type before Content-Length.
    let req1 = json!({ "jsonrpc": "2.0", "id": "req-ping", "method": "ping" }).to_string();
    let req2 = json!({
        "jsonrpc": "2.0",
        "id": "req-step",
        "method": "tools/call",
        "params": { "name": "step_frames", "arguments": { "frames": 1 } }
    })
    .to_string();
    let mut wire_in = String::new();
    wire_in.push_str(&format!(
        "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
        req1.len(),
        req1
    ));
    wire_in.push_str(&format!("Content-Length: {}\r\n\r\n{}", req2.len(), req2));

    let mut wire_out = Vec::new();
    server
        .serve_io(
            BufReader::new(Cursor::new(wire_in.as_bytes())),
            &mut wire_out,
        )
        .expect("serve_io content-length");
    let out_str = String::from_utf8(wire_out).unwrap();
    assert!(out_str.starts_with("Content-Length: "));
    let mut cursor = out_str.as_str();
    let mut frames = Vec::new();
    while !cursor.is_empty() {
        let rest = cursor.strip_prefix("Content-Length: ").unwrap();
        let (len_str, after_hdr) = rest.split_once("\r\n\r\n").unwrap();
        let len: usize = len_str.parse().unwrap();
        let (body, tail) = after_hdr.split_at(len);
        frames.push(serde_json::from_str::<Value>(body).unwrap());
        cursor = tail;
    }
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["id"], "req-ping");
    assert_eq!(frames[0]["result"], json!({}));
    assert_eq!(frames[1]["id"], "req-step");
    assert_eq!(frames[1]["result"]["isError"], true);

    // 2. MCP 2025-03-26 JSON-RPC batch support and version negotiation.
    let newer_init: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "method": "initialize",
                    "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name":"test-agent","version":"1.0"} }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        newer_init["result"]["protocolVersion"],
        MCP_PROTOCOL_VERSION_2025
    );

    let batch_reply: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!([
                    { "jsonrpc": "2.0", "id": 1, "method": "ping" },
                    { "jsonrpc": "2.0", "method": "notifications/initialized" },
                    { "jsonrpc": "2.0", "id": 2, "method": "fn64/session_status", "params": {} }
                ])
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    let arr = batch_reply.as_array().expect("batch returns array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], 1);
    assert_eq!(arr[1]["id"], 2);
    assert_eq!(arr[1]["result"]["title_id"], "static-check");

    // Empty batch -> single -32600; all-notification batch -> None.
    let empty_batch: Value =
        serde_json::from_str(&server.handle_raw_message("[]").unwrap()).unwrap();
    assert_eq!(empty_batch["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert!(server
        .handle_raw_message(
            &json!([{ "jsonrpc": "2.0", "method": "notifications/initialized" }]).to_string(),
        )
        .is_none());

    // 3. Unknown fields in tool arguments are rejected loudly with -32602 (never silently ignored).
    let typo_read: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 30,
                    "method": "tools/call",
                    "params": {
                        "name": "rdram_read",
                        "arguments": {
                            "addr": "0x80000000",
                            "len": 4,
                            "snapshotId": "does-not-exist"
                        }
                    }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(typo_read["error"]["code"], JSONRPC_INVALID_PARAMS);

    let extra_status: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 31,
                    "method": "tools/call",
                    "params": {
                        "name": "session_status",
                        "arguments": { "unexpected": true }
                    }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(extra_status["error"]["code"], JSONRPC_INVALID_PARAMS);

    // 4. Direct JSON-RPC errors, unknown resource (-32002), parse/request/method errors.
    let direct_err: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({ "jsonrpc": "2.0", "id": 10, "method": "fn64/step_frames", "params": { "frames": 1 } })
                    .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(direct_err["error"]["code"], JSONRPC_DOMAIN_ERROR);

    let missing_res: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "resources/read",
                    "params": { "uri": "fn64://session/does-not-exist" }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(missing_res["error"]["code"], JSONRPC_RESOURCE_NOT_FOUND);

    let parse_err: Value =
        serde_json::from_str(&server.handle_raw_message("{bad json").unwrap()).unwrap();
    assert_eq!(parse_err["error"]["code"], JSONRPC_PARSE_ERROR);

    let invalid_req: Value = serde_json::from_str(
        &server
            .handle_raw_message(&json!({ "jsonrpc": "1.0", "id": 1, "method": "ping" }).to_string())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(invalid_req["error"]["code"], JSONRPC_INVALID_REQUEST);

    let unknown_method: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "no/such/method" }).to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unknown_method["error"]["code"], JSONRPC_METHOD_NOT_FOUND);

    let unknown_tool: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": { "name": "nonexistent_tool", "arguments": {} }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unknown_tool["error"]["code"], JSONRPC_INVALID_PARAMS);

    // 5. Snapshot cap, duplicate ID, inverted frame range, min_calls=0, and non-scalar id.
    call_mcp_tool(&mut server, 20, "snapshot_capture", json!({ "id": "s1" }));
    let dup: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 21,
                    "method": "tools/call",
                    "params": { "name": "snapshot_capture", "arguments": { "id": "s1" } }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(dup["result"]["isError"], true);

    let cap: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 22,
                    "method": "tools/call",
                    "params": { "name": "snapshot_capture", "arguments": { "id": "s2" } }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cap["result"]["isError"], true);
    assert!(cap["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap()
        .contains("snapshot limit exceeded"));

    let bad_id: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({ "jsonrpc": "2.0", "id": { "bad": true }, "method": "ping" }).to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bad_id["error"]["code"], JSONRPC_INVALID_REQUEST);

    let inverted_frames: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 23,
                    "method": "tools/call",
                    "params": {
                        "name": "call_census",
                        "arguments": { "from_frame": 10, "to_frame": 2 }
                    }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inverted_frames["result"]["isError"], true);

    let zero_min_calls: Value = serde_json::from_str(
        &server
            .handle_raw_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 24,
                    "method": "tools/call",
                    "params": {
                        "name": "call_census",
                        "arguments": { "min_calls": 0 }
                    }
                })
                .to_string(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(zero_min_calls["result"]["isError"], true);
}

#[test]
fn rdram_diff_handles_both_layouts_signed_types_bitmasks_and_nan_safely() {
    let mut before = vec![0u8; 0x40];
    let mut after = vec![0u8; 0x40];

    before[0x04..0x06].copy_from_slice(&(-10i16).to_be_bytes());
    after[0x04..0x06].copy_from_slice(&(-25i16).to_be_bytes());

    before[0x10..0x14].copy_from_slice(&0x0000_0001u32.to_be_bytes());
    after[0x10..0x14].copy_from_slice(&0x0000_0005u32.to_be_bytes());

    before[0x20..0x24].copy_from_slice(&0x7FC0_0000u32.to_be_bytes());
    after[0x20..0x24].copy_from_slice(&1.5f32.to_be_bytes());

    let i16_res = diff_rdram_snapshots(
        &before,
        &after,
        RdramLayout::BigEndian,
        &RdramDiffQuery {
            before_snapshot_id: "b",
            after_snapshot_id: "a",
            start_addr: 0x8000_0000,
            len: Some(0x10),
            value_type: ScanValueType::I16,
            predicate: DiffPredicate::Decreased,
            candidates: None,
            limit: 64,
        },
    )
    .unwrap();
    assert_eq!(i16_res.report.total_matches, 1);
    assert_eq!(i16_res.report.matches[0].addr_hex, "0x80000004");
    assert_eq!(i16_res.report.matches[0].before_value, Some(-10.0));
    assert_eq!(i16_res.report.matches[0].after_value, Some(-25.0));
    assert_eq!(i16_res.report.matches[0].delta, Some(-15.0));

    let bit_res = diff_rdram_snapshots(
        &before,
        &after,
        RdramLayout::BigEndian,
        &RdramDiffQuery {
            before_snapshot_id: "b",
            after_snapshot_id: "a",
            start_addr: 0x8000_0000,
            len: Some(0x40),
            value_type: ScanValueType::U32,
            predicate: DiffPredicate::BitmaskChanged { mask: 0x0000_0004 },
            candidates: None,
            limit: 64,
        },
    )
    .unwrap();
    assert_eq!(bit_res.report.total_matches, 1);
    assert_eq!(bit_res.report.matches[0].addr_hex, "0x80000010");

    let nan_res = diff_rdram_snapshots(
        &before,
        &after,
        RdramLayout::BigEndian,
        &RdramDiffQuery {
            before_snapshot_id: "b",
            after_snapshot_id: "a",
            start_addr: 0x8000_0020,
            len: Some(4),
            value_type: ScanValueType::F32,
            predicate: DiffPredicate::Changed,
            candidates: None,
            limit: 64,
        },
    )
    .unwrap();
    assert_eq!(nan_res.report.total_matches, 1);
    assert_eq!(nan_res.report.matches[0].before_hex, "0x7fc00000");
    assert_eq!(nan_res.report.matches[0].before_value, None);
    assert_eq!(nan_res.report.matches[0].after_value, Some(1.5));
    let serialized = serde_json::to_string(&nan_res.report).unwrap();
    let roundtrip: fn64_inspect::RdramDiffReport = serde_json::from_str(&serialized).unwrap();
    assert_eq!(roundtrip, nan_res.report);

    let err = diff_rdram_snapshots(
        &[0u8; 6],
        &[0u8; 6],
        RdramLayout::WordNative,
        &RdramDiffQuery {
            before_snapshot_id: "b",
            after_snapshot_id: "a",
            start_addr: 0x8000_0000,
            len: None,
            value_type: ScanValueType::U8,
            predicate: DiffPredicate::Changed,
            candidates: None,
            limit: 16,
        },
    )
    .unwrap_err();
    assert!(matches!(
        err,
        InspectError::UnalignedRdramLength { rdram_len: 6 }
    ));
}

#[test]
fn mcp_meta_is_accepted_and_truncated_candidate_sets_refuse_refinement() {
    let initial = LiveGuestState {
        rdram: vec![0u8; 0x0010_0000],
        dl_roots: Vec::new(),
        projection_calls: Vec::new(),
        call_events: Vec::new(),
        symbols: Vec::new(),
    };
    let backend = LiveSessionBackend::new(
        "synthetic-truncation",
        None,
        RdramLayout::WordNative,
        initial,
        |_frame, _pads, state| {
            state.rdram.fill(0xFF);
            Ok(())
        },
    )
    .unwrap();
    let mut server = McpServer::new(InspectSession::new(Box::new(backend)));

    // MCP reserves `_meta` on request params (e.g. `progressToken`); strict
    // tool arguments must still reject unknown fields.
    let meta_call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "snapshot_capture",
            "arguments": { "id": "before" },
            "_meta": { "progressToken": "tok-1" }
        }
    });
    let raw = server.handle_raw_message(&meta_call.to_string()).unwrap();
    let resp: Value = serde_json::from_str(&raw).unwrap();
    assert!(
        resp.get("error").is_none(),
        "_meta must be accepted: {resp}"
    );
    assert_eq!(resp["result"]["isError"], false);

    let read_call = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "resources/read",
        "params": { "uri": "fn64://session/status", "_meta": { "progressToken": 7 } }
    });
    let raw = server.handle_raw_message(&read_call.to_string()).unwrap();
    let resp: Value = serde_json::from_str(&raw).unwrap();
    assert_ne!(
        resp["error"]["code"], JSONRPC_INVALID_PARAMS,
        "resources/read must accept _meta: {resp}"
    );

    let bad_args = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "snapshot_capture", "arguments": { "id": "x", "_meta": {} } }
    });
    let raw = server.handle_raw_message(&bad_args.to_string()).unwrap();
    let resp: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(resp["error"]["code"], JSONRPC_INVALID_PARAMS);

    call_mcp_tool(&mut server, 4, "step_frames", json!({ "frames": 1 }));
    let report = call_mcp_tool(
        &mut server,
        5,
        "rdram_diff",
        json!({
            "before_snapshot_id": "before",
            "value_type": "u8",
            "predicate": { "kind": "changed" },
            "save_candidate_set_id": "huge",
            "limit": 4
        }),
    );
    assert_eq!(report["candidate_set_truncated"], true);

    let refine = json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": {
            "name": "rdram_diff",
            "arguments": {
                "before_snapshot_id": "before",
                "value_type": "u8",
                "predicate": { "kind": "changed" },
                "refine_candidate_set_id": "huge"
            }
        }
    });
    let raw = server.handle_raw_message(&refine.to_string()).unwrap();
    let resp: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    assert!(
        resp["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("truncated"),
        "{resp}"
    );
}

#[test]
fn stdio_echoes_unicode_request_ids() {
    let mut server = build_synthetic_live_server();
    for width in 0..16 {
        let id = format!("{}東京", "x".repeat(width));
        let request = json!({"id": id, "jsonrpc": "2.0", "method": "ping"}).to_string();
        let mut output = Vec::new();
        server.serve_io(Cursor::new(request), &mut output).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&output).unwrap(),
            json!({"id":id,"jsonrpc":"2.0","result":{}})
        );
    }
}

#[test]
fn params_and_tool_arguments_validate_shape_before_dispatch() {
    let mut server = build_synthetic_live_server();
    for (method, params) in [
        ("ping", json!(42)),
        ("ping", Value::Null),
        (
            "tools/call",
            json!({"name":"snapshot_capture", "arguments":["positional"]}),
        ),
        (
            "tools/call",
            json!({"name":"session_status", "arguments":null}),
        ),
    ] {
        let reply = server
            .handle_value(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .unwrap();
        assert_eq!(reply.error.map(|e| e.code), Some(JSONRPC_INVALID_PARAMS));
    }
    assert!(server.session().list_snapshots().is_empty());
    assert!(server
        .handle_value(json!({"jsonrpc":"2.0","id":1,"method":"ping","params":[]}))
        .unwrap()
        .error
        .is_none());
}

#[test]
fn direct_and_mcp_notifications_apply_side_effects_without_replies() {
    let mut server = build_synthetic_live_server();
    let batch = json!([
        {"jsonrpc":"2.0","method":"fn64/snapshot_capture","params":{"id":"direct"}},
        {"jsonrpc":"2.0","method":"tools/call","params":{"name":"snapshot_capture","arguments":{"id":"mcp"}}}
    ]);
    assert!(server.handle_raw_message(&batch.to_string()).is_none());
    let ids: Vec<_> = server
        .session()
        .list_snapshots()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(ids, ["direct", "mcp"]);
}

#[test]
fn watch_selection_rejects_duplicates_and_limits_total_bytes() {
    use fn64_inspect::WatchRole;
    let mut server = build_synthetic_live_server();
    let session = server.session_mut();
    session
        .add_watch("large", 0, 65536, None, WatchRole::Custom, false)
        .unwrap();
    session
        .add_watch("small", 0, 1, None, WatchRole::Custom, false)
        .unwrap();
    let labels = ["small".to_owned(), " small ".to_owned()];
    assert!(
        matches!(session.diff_watches("live", None, Some(&labels)), Err(InspectError::InvalidArgument(msg)) if msg.contains("duplicate"))
    );
    let limit = fn64_inspect::DEFAULT_MAX_WATCHES;
    let too_many = vec!["small".to_owned(); limit + 1];
    assert!(
        matches!(session.diff_watches("live", None, Some(&too_many)), Err(InspectError::WatchLimitExceeded {limit: actual}) if actual == limit)
    );
    let both = ["small".to_owned(), "large".to_owned()];
    for selection in [None, Some(both.as_slice())] {
        assert!(
            matches!(session.diff_watches("live", None, selection), Err(InspectError::InvalidArgument(msg)) if msg.contains("scan budget"))
        );
    }
    assert!(session
        .diff_watches("live", None, Some(&["large".to_owned()]))
        .is_ok());
}

#[test]
fn scan_candidates_round_trip_at_physical_end_and_oversized_storage_is_rejected() {
    use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
    let backing = vec![0; 16 * 1024 * 1024 + 4];
    let physical = &backing[..DEFAULT_RDRAM_SIZE];
    for layout in [RdramLayout::WordNative, RdramLayout::BigEndian] {
        for alias in [0, 0x8000_0000, 0xa000_0000] {
            let end = alias | DEFAULT_RDRAM_SIZE as u32;
            assert!(fn64_inspect::physical_offset(end).is_none());
            assert!(fn64_inspect::dump_display_list(
                physical,
                end - 8,
                Some(end),
                fn64_inspect::DlMode::RawRdp,
                layout
            )
            .is_ok());
            let query = RdramDiffQuery {
                before_snapshot_id: "a",
                after_snapshot_id: "b",
                start_addr: alias | (DEFAULT_RDRAM_SIZE as u32 - 8),
                len: None,
                value_type: ScanValueType::U32,
                predicate: DiffPredicate::Unchanged,
                candidates: None,
                limit: 2,
            };
            let result = diff_rdram_snapshots(physical, physical, layout, &query).unwrap();
            assert_eq!(
                result.matched_addrs,
                [query.start_addr, query.start_addr + 4]
            );
            let refined = RdramDiffQuery {
                candidates: Some(&result.matched_addrs),
                ..query.clone()
            };
            assert_eq!(
                diff_rdram_snapshots(physical, physical, layout, &refined)
                    .unwrap()
                    .matched_addrs,
                result.matched_addrs
            );
            let over = RdramDiffQuery {
                len: Some(12),
                ..query
            };
            assert!(diff_rdram_snapshots(&backing, &backing, layout, &over).is_err());
        }
        assert!(fn64_inspect::read_rdram_region("live", 0, &backing, 0, 4, None, layout).is_err());
        assert!(StaticSnapshotBackend::new(
            "mixed",
            None,
            layout,
            backing.clone(),
            vec![],
            vec![],
            vec![],
            vec![]
        )
        .is_err());
    }
}

#[test]
fn callback_error_preserves_committed_frame() {
    check_failed_frame(false);
}

#[test]
fn trace_shrink_preserves_committed_frame() {
    check_failed_frame(true);
}

fn check_failed_frame(shrink_trace: bool) {
    let initial = LiveGuestState {
        rdram: vec![0; 4],
        dl_roots: vec![],
        projection_calls: vec![],
        call_events: vec![],
        symbols: vec![],
    };
    let backend = LiveSessionBackend::new(
        "atomic-frame",
        None,
        RdramLayout::BigEndian,
        initial,
        move |frame, _, state| {
            state.rdram[0] = frame as u8;
            state.dl_roots.push(frame as u32);
            if frame == 1 {
                state.projection_calls.push(ProjectionCallRecord {
                    callee_vram: 1,
                    return_address: 2,
                    arg0_dest_vram: 3,
                    aspect_bits: 0,
                });
                return Ok(());
            }
            state.projection_calls.clear();
            if shrink_trace {
                Ok(())
            } else {
                Err(InspectError::InvalidArgument("callback failed".into()))
            }
        },
    )
    .unwrap();
    let mut session = InspectSession::new(Box::new(backend));
    assert!(session.step_frames(2, Some("unreached"), false).is_err());
    assert!(session.list_snapshots().is_empty());
    let captured = session.capture_snapshot("last-good", false).unwrap();
    assert_eq!(captured.frame, 1);
    assert_eq!(
        session
            .read_rdram(0, 1, None, Some("last-good"))
            .unwrap()
            .bytes_hex,
        "01"
    );
    assert_eq!(session.status().display_list_roots_hex, ["0x00000001"]);
    assert_eq!(captured.projection_call_index, 1);
}

#[test]
fn same_row_hud_rectangles_produce_anchor_specific_bounds() {
    let mut rdram = vec![0; 32];
    let mut view = RdramViewMut::from_storage(&mut rdram);
    for (index, x) in [20, 260, 280].into_iter().enumerate() {
        write_cmd(
            &mut view,
            index as u32 * 8,
            0xe400_0000 | (((x + 20) * 4) << 12) | (220 * 4),
            ((x * 4) << 12) | (200 * 4),
        );
    }
    write_cmd(&mut view, 24, 0xdf00_0000, 0);
    let backend = StaticSnapshotBackend::new(
        "hud",
        None,
        RdramLayout::WordNative,
        rdram,
        vec![0],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let draft = InspectSession::new(Box::new(backend))
        .draft_title_profile(None, None)
        .unwrap();
    let mut anchors = draft.hud_anchors;
    anchors.sort_by(|a, b| a.anchor.cmp(&b.anchor));
    assert_eq!(anchors.len(), 2);
    for (draft, (anchor, left, right, addrs)) in anchors.iter().zip([
        ("BottomLeft", 20.0, 40.0, vec!["0x00000000"]),
        (
            "BottomRight",
            260.0,
            300.0,
            vec!["0x00000008", "0x00000010"],
        ),
    ]) {
        assert_eq!(draft.anchor, anchor);
        assert_eq!(
            (draft.ulx, draft.lrx, draft.width),
            (left, right, right - left)
        );
        assert_eq!(draft.cluster_count, addrs.len());
        assert_eq!(draft.dl_addrs_hex, addrs);
    }
}

#[test]
fn scaffold_passes_title_to_a_literal_format_string() {
    let backend = StaticSnapshotBackend::new(
        "Arena {EU} \"A\"",
        None,
        RdramLayout::WordNative,
        vec![0; 4],
        vec![],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let draft = InspectSession::new(Box::new(backend))
        .draft_title_profile(None, None)
        .unwrap();
    assert!(draft
        .rust_scaffold
        .lines()
        .any(|line| line.trim()
            == r#"todo!("wire compiled TitleManifest for {}", "Arena {EU} \"A\"")"#));
}

#[test]
fn predicate_schema_and_decoder_agree_for_every_kind() {
    let mut server = build_synthetic_live_server();
    let reply = server
        .handle_value(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .unwrap()
        .result
        .unwrap();
    let diff = reply["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "rdram_diff")
        .unwrap();
    let branches = diff["inputSchema"]["properties"]["predicate"]["oneOf"]
        .as_array()
        .unwrap();
    let cases = [
        json!({"kind":"changed"}),
        json!({"kind":"unchanged"}),
        json!({"kind":"increased"}),
        json!({"kind":"decreased"}),
        json!({"kind":"delta","delta":2,"tolerance":1}),
        json!({"kind":"equals","value":2,"tolerance":1}),
        json!({"kind":"in-range","min":1,"max":2}),
        json!({"kind":"bitmask-changed","mask":1}),
    ];
    assert_eq!(branches.len(), cases.len());
    for valid in cases {
        let branch = branches
            .iter()
            .find(|b| b["properties"]["kind"]["const"] == valid["kind"])
            .unwrap();
        assert_eq!(branch["type"], "object");
        assert_eq!(branch["additionalProperties"], false);
        assert!(serde_json::from_value::<DiffPredicate>(valid.clone()).is_ok());
        let required = branch["required"].as_array().unwrap();
        let props = branch["properties"].as_object().unwrap();
        assert_eq!(props.len(), valid.as_object().unwrap().len());
        assert!(required
            .iter()
            .all(|key| valid.get(key.as_str().unwrap()).is_some()));
        if props.contains_key("mask") {
            assert_eq!(props["mask"]["minimum"], 1);
            assert_eq!(props["mask"]["maximum"], u32::MAX);
            for (sample, accepted) in [
                (json!(1.0), true),
                (json!(u32::MAX), true),
                (json!(0), false),
                (json!(-1), false),
                (json!(1.5), false),
                (json!(u64::from(u32::MAX) + 1), false),
            ] {
                let mut candidate = valid.clone();
                candidate["mask"] = sample;
                assert_eq!(
                    serde_json::from_value::<DiffPredicate>(candidate).is_ok(),
                    accepted
                );
            }
        }
        if props.contains_key("tolerance") {
            assert_eq!(props["tolerance"]["minimum"], 0);
            let mut candidate = valid.clone();
            candidate["tolerance"] = json!(-1);
            assert!(serde_json::from_value::<DiffPredicate>(candidate).is_err());
        }
        for key in [
            "kind",
            "delta",
            "tolerance",
            "value",
            "min",
            "max",
            "mask",
            "extra",
        ] {
            let mut sample = valid.clone();
            if sample.as_object_mut().unwrap().remove(key).is_some() {
                assert!(props.contains_key(key));
                let decoded = serde_json::from_value::<DiffPredicate>(sample).is_ok();
                assert_eq!(
                    decoded,
                    !required.contains(&json!(key)),
                    "{valid} without {key}"
                );
                let ty = match key {
                    "kind" => "string",
                    "mask" => "integer",
                    _ => "number",
                };
                assert_eq!(props[key]["type"], ty);
                let mut wrong = valid.clone();
                wrong[key] = json!(false);
                assert!(serde_json::from_value::<DiffPredicate>(wrong).is_err());
            } else {
                sample[key] = json!(1);
                assert_eq!(
                    serde_json::from_value::<DiffPredicate>(sample).is_ok(),
                    props.contains_key(key),
                    "{valid} with extra {key}"
                );
            }
        }
    }
}

#[test]
fn mcp_requires_named_params() {
    let mut server = build_synthetic_live_server();
    for (method, params) in [
        ("tools/call", json!(["snapshot_capture", {"id":"array"}])),
        ("resources/read", json!(["fn64://session/status"])),
        ("initialize", json!([])),
    ] {
        let reply = server
            .handle_value(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .unwrap();
        assert_eq!(
            reply.error.map(|e| e.code),
            Some(JSONRPC_INVALID_PARAMS),
            "{method}"
        );
    }
    assert!(server.session().list_snapshots().is_empty());
}

#[test]
fn initialize_validates_all_required_fields() {
    let mut server = build_synthetic_live_server();
    let valid = json!({"protocolVersion":MCP_PROTOCOL_VERSION_2025,
        "capabilities":{},"clientInfo":{"name":"test","version":"1"}});
    for (path, invalid) in [
        ("/protocolVersion", json!(3)),
        ("/capabilities", json!([])),
        ("/clientInfo", json!([])),
        ("/clientInfo/name", json!(9)),
        ("/clientInfo/version", Value::Null),
    ] {
        let mut params = valid.clone();
        *params.pointer_mut(path).unwrap() = invalid;
        let reply = server
            .handle_value(json!({"jsonrpc":"2.0","id":7,"method":"initialize","params":params}))
            .unwrap();
        assert_eq!(
            reply.error.map(|e| e.code),
            Some(JSONRPC_INVALID_PARAMS),
            "{path}"
        );
    }
    for field in ["protocolVersion", "capabilities", "clientInfo"] {
        let mut params = valid.clone();
        params.as_object_mut().unwrap().remove(field);
        let reply = server
            .handle_value(json!({"jsonrpc":"2.0","id":7,"method":"initialize","params":params}))
            .unwrap();
        assert_eq!(
            reply.error.map(|e| e.code),
            Some(JSONRPC_INVALID_PARAMS),
            "{field}"
        );
    }
}

#[test]
fn live_step_limits_staged_frame_copies_before_the_callback() {
    let state = LiveGuestState {
        rdram: vec![0; 4],
        dl_roots: vec![],
        symbols: vec![],
        call_events: vec![],
        projection_calls: vec![],
    };
    use std::sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    };
    let calls = Arc::new(AtomicU32::new(0));
    let callback_calls = Arc::clone(&calls);
    let backend = LiveSessionBackend::new(
        "bounded",
        None,
        RdramLayout::BigEndian,
        state,
        move |_, _, _| {
            callback_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
    )
    .unwrap();
    let mut session = InspectSession::new(Box::new(backend));
    assert!(session.step_frames(33, None, false).is_err());
    assert_eq!(session.status().frame, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(session.step_frames(32, None, false).unwrap().0.frame, 32);
    assert_eq!(calls.load(Ordering::Relaxed), 32);
}

#[test]
fn stdio_rejects_even_identical_duplicate_lengths() {
    let mut server = build_synthetic_live_server();
    let msg =
        json!({"jsonrpc":"2.0","id":1,"method":"fn64/snapshot_capture","params":{"id":"dup"}})
            .to_string();
    for len in [msg.len(), msg.len() + 1] {
        let wire = format!(
            "Content-Length: {len}\r\ncOnTeNt-LeNgTh: {}\r\n\r\n{msg}",
            msg.len()
        );
        let err = server.serve_io(Cursor::new(wire), Vec::new()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("duplicate Content-Length"));
        assert!(server.session().list_snapshots().is_empty());
    }
}

#[test]
fn ndjson_preserves_non_json_whitespace_for_the_parser() {
    let mut server = build_synthetic_live_server();
    let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"}).to_string();
    for line in [
        format!("\u{a0}{ping}"),
        format!("{ping}\u{2003}"),
        format!("\u{b}{ping}"),
    ] {
        let mut output = vec![];
        server.serve_io(Cursor::new(line), &mut output).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&output).unwrap()["error"]["code"],
            JSONRPC_PARSE_ERROR
        );
    }
    let mut output = vec![];
    server
        .serve_io(Cursor::new(format!(" \t{ping}\r\n")), &mut output)
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&output).unwrap()["id"], 1);
}
