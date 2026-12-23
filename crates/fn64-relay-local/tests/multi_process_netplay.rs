//! Multi-process, fault-injected Stage 5 Netplay integration tests.
//!
//! Exercises:
//! 1. Two isolated OS child processes (each with its own profile directory and
//!    local `.sav` file) playing a lockstep synthetic N64 match through
//!    `LocalRelayServer` + `FaultProxy`, with host-pushed in-memory save sync
//!    (leaving guest's disk `.sav` untouched), mid-match controller port handoff,
//!    audio wait-fade during `Missing` stalls, and identical per-poll
//!    `SimulationStateDigest` + VI framebuffer SHA-256 hashes.
//! 2. Policy-bound handshake rejection on `SimulationPolicyDigest` mismatch.
//! 3. Loud desync trap on a 1-bit digest fault + desync replay bundle export.
//! 4. `DirectLanTransport` behind the same `NetplayTransport` trait + RTT ping
//!    + spectator boot-from-start replay chunks.
//! 5. Multi-room memory-bound soak enforcing `max_rooms`, `max_peers_per_room`,
//!    `max_conns_per_ip`, join key verification, and idle TTL eviction.

use fn64_abi::{
    advance_virtual_time, boot_thread0, configure_tv_type, next_device_deadline,
    osContGetReadData_recomp, osContInit_recomp, osContStartReadData_recomp,
    osCreateMesgQueue_recomp, osInitialize_recomp, osRecvMesg_recomp, osSetEventMesg_recomp,
    osViSetMode_recomp, osViSwapBuffer_recomp, run_one_step, set_controller_port_state,
    set_render_backend, sim_time, simulation_state_digest, AuthoritativeControllerInput,
    RecompContext,
};
use fn64_relay_local::{
    DirectLanTransport, FaultProfile, FaultProxy, LocalRelayServer, LockstepNetplaySession,
    ManualClock, NetplayPolicyInputs, NetplaySessionError, RelayConfig, RoomEntry,
    TransportError, WsRelayTransport,
};
use fn64_render::{RenderBackend, RenderConfig};
use fn64_render_reference::ReferenceBackend;
use fn64_runtime::multiplayer::wire::{
    HandshakeConfig, HandshakeMismatch, NetplayPeer, PortOwnership, NETPLAY_PROTOCOL_VERSION,
};
use fn64_runtime::multiplayer::{
    ControllerPollOrdinal, ControllerPort, ControllerPortSet, InputDelay, NetplaySessionId,
    SimulationStateDigest,
};
use fn64_runtime::{
    rdram::DEFAULT_RDRAM_SIZE, ContInput, PortState, RdramAddr, RdramView, RdramViewMut, TvType,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SESSION_ID: NetplaySessionId = NetplaySessionId::from_bytes([
    0x46, 0x4E, 0x36, 0x34, 0x4E, 0x45, 0x54, 0x53, 0x35, 0x54, 0x45, 0x53, 0x54, 0x00, 0x00, 0x01,
]);

const MATCH_POLLS: u64 = 8;
const HANDOFF_POLL: u64 = 4;

const SI_Q: u32 = 0x1000;
const SI_B: u32 = 0x1100;
const VI_Q: u32 = 0x1200;
const VI_B: u32 = 0x1300;
const CONT_STATUS: u32 = 0x1800;
const CONT_PATTERN: u32 = 0x1880;
const CONT_PADS: u32 = 0x1900;
const VI_MODE: u32 = 0x1A00;
const SIM_STATE_ADDR: u32 = 0x2000;
const SAVE_SCRATCH_ADDR: u32 = 0x3000;
const FB_ADDR: u32 = 0x10_0000;
const FB_WIDTH: u32 = 32;
const FB_HEIGHT: u32 = 16;

thread_local! {
    static GUEST_FRAMES_DONE: Cell<u64> = const { Cell::new(0) };
}

fn create(url: &str, private: bool) -> (WsRelayTransport, String) {
    let host = WsRelayTransport::connect(url, RoomEntry::Create { private }).unwrap();
    let code = host.credentials().unwrap().code.clone();
    (host, code)
}

fn join(url: &str, code: &str, join_key: Option<&str>) -> Result<WsRelayTransport, TransportError> {
    WsRelayTransport::connect(url, RoomEntry::Join { code, join_key })
}

fn sample_policy(boot_save: Option<&[u8]>) -> NetplayPolicyInputs {
    NetplayPolicyInputs {
        rdp_retirement_policy: "raw-dpc-deterministic-v1".to_owned(),
        audio_policy: "lle-deterministic-v1".to_owned(),
        widescreen_digest_hex: "0000000000000000".to_owned(),
        boot_context_sha256_hex: "11".repeat(32),
        simulation_settings_digest_hex: "22".repeat(32),
        boot_save_sha256_hex: boot_save.map(|b| hex_str(&Sha256::digest(b))),
    }
}

fn handshake_config(policy: &NetplayPolicyInputs) -> HandshakeConfig {
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2]);
    HandshakeConfig {
        session: SESSION_ID,
        protocol_version: NETPLAY_PROTOCOL_VERSION,
        rom_sha256: [0xAB; 32],
        runtime_build: [0xCD; 32],
        tv_type: TvType::Ntsc,
        ports,
        ownership: PortOwnership {
            host: ControllerPortSet::from_ports([ControllerPort::PORT_1]),
            guest: ControllerPortSet::from_ports([ControllerPort::PORT_2]),
        },
        input_delay: InputDelay::new(2),
        capacity: NonZeroU16::new(16).unwrap(),
        simulation_policy: policy.digest(),
    }
}

fn hex_str(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 0x0F) as usize] as char);
    }
    s
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkerSpec {
    role: String,
    relay_url: String,
    /// The host worker writes `code key` here once the relay issues them.
    invite_path: PathBuf,
    profile_dir: PathBuf,
    result_path: PathBuf,
    host_boot_save_hex: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkerResult {
    role: String,
    per_poll_digests: Vec<String>,
    vi_framebuffer_sha256: String,
    in_memory_boot_save_hex: Option<String>,
    local_save_file_untouched: bool,
    wait_fades_exercised: u64,
    elapsed_ms: u64,
}

fn kseg0(offset: u32) -> u64 {
    0xFFFF_FFFF_8000_0000u64 | u64::from(offset)
}

fn ctx0() -> RecompContext {
    unsafe { std::mem::zeroed() }
}

unsafe extern "C" fn netplay_synth_guest(rdram: *mut u8, _ctx: *mut RecompContext) {
    let mut ctx = ctx0();
    osInitialize_recomp(rdram, &mut ctx);

    for (q, b) in [(SI_Q, SI_B), (VI_Q, VI_B)] {
        let mut c = ctx0();
        c.r4 = kseg0(q);
        c.r5 = kseg0(b);
        c.r6 = 4;
        osCreateMesgQueue_recomp(rdram, &mut c);
    }
    for (ev, q, msg) in [
        (5u32, SI_Q, 0x51u32),
        (fn64_runtime::executor::OS_EVENT_VI, VI_Q, 0x71),
    ] {
        let mut c = ctx0();
        c.r4 = u64::from(ev);
        c.r5 = kseg0(q);
        c.r6 = u64::from(msg);
        osSetEventMesg_recomp(rdram, &mut c);
    }

    {
        let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
        let mut view = RdramViewMut::from_storage(slice);
        let words: [(u32, u32); 15] = [
            (0x00, 2),
            (0x04, 0x0000_320E),
            (0x08, FB_WIDTH),
            (0x0C, 0x03E5_2239),
            (0x10, 0x0000_020D),
            (0x14, 0x0000_0C15),
            (0x18, 0x0C15_0C15),
            (0x1C, 0x006C_02EC),
            (0x20, 0x0000_0200),
            (0x24, 0),
            (0x28, FB_WIDTH * 2),
            (0x2C, 0x0000_0400),
            (0x30, 0x0025_01FF),
            (0x34, 0x000E_0204),
            (0x38, 0x0000_0200),
        ];
        for (off, val) in words {
            view.write_u32(RdramAddr::from_offset(VI_MODE + off), val);
        }
    }
    let mut vi = ctx0();
    vi.r4 = kseg0(VI_MODE);
    osViSetMode_recomp(rdram, &mut vi);

    let mut init = ctx0();
    init.r4 = kseg0(SI_Q);
    init.r5 = kseg0(CONT_PATTERN);
    init.r6 = kseg0(CONT_STATUS);
    osContInit_recomp(rdram, &mut init);

    let mut acc = 0x51A7_9001u32;
    for poll in 0..MATCH_POLLS {
        let mut sr = ctx0();
        sr.r4 = kseg0(SI_Q);
        osContStartReadData_recomp(rdram, &mut sr);
        let mut recv = ctx0();
        recv.r4 = kseg0(SI_Q);
        recv.r6 = 1;
        osRecvMesg_recomp(rdram, &mut recv);

        let mut gr = ctx0();
        gr.r4 = kseg0(CONT_PADS);
        osContGetReadData_recomp(rdram, &mut gr);

        let (p0, p1, save_word) = {
            let slice = std::slice::from_raw_parts(rdram, DEFAULT_RDRAM_SIZE);
            let view = RdramView::from_storage(slice);
            let read_pad = |base: u32| -> u32 {
                let b = u32::from(view.read_u16(RdramAddr::from_offset(base)));
                let x = u32::from(view.read_u8(RdramAddr::from_offset(base + 2)));
                let y = u32::from(view.read_u8(RdramAddr::from_offset(base + 3)));
                (b << 16) | (x << 8) | y
            };
            (
                read_pad(CONT_PADS),
                read_pad(CONT_PADS + 6),
                view.read_u32(RdramAddr::from_offset(SAVE_SCRATCH_ADDR)),
            )
        };
        acc = acc
            .wrapping_mul(1_664_525)
            .wrapping_add(p0 ^ p1.rotate_left(9) ^ save_word);

        {
            let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
            let mut view = RdramViewMut::from_storage(slice);
            view.write_u32(RdramAddr::from_offset(SIM_STATE_ADDR), acc);
            view.write_u32(RdramAddr::from_offset(SIM_STATE_ADDR + 4), poll as u32);
            // Paint deterministic RGBA5551 pixels into the VI framebuffer so
            // VI scanout hash proves visual output equivalence too.
            let px = ((acc as u16) | 1) as u32;
            let word = (px << 16) | px;
            for i in 0..((FB_WIDTH * FB_HEIGHT) / 2) {
                view.write_u32(RdramAddr::from_offset(FB_ADDR + i * 4), word ^ i);
            }
        }

        let mut swap = ctx0();
        swap.r4 = kseg0(FB_ADDR);
        osViSwapBuffer_recomp(rdram, &mut swap);

        GUEST_FRAMES_DONE.set(poll + 1);
        let mut vi_recv = ctx0();
        vi_recv.r4 = kseg0(VI_Q);
        vi_recv.r6 = 1;
        osRecvMesg_recomp(rdram, &mut vi_recv);
    }
}

fn scripted_port_input(port: ControllerPort, poll: u64) -> ContInput {
    match port.index() {
        0 => ContInput {
            button: if poll.is_multiple_of(2) { 0x8000 } else { 0x4000 },
            stick_x: ((poll as i8) * 9).wrapping_sub(30),
            stick_y: 45 - (poll as i8) * 5,
        },
        _ => ContInput {
            button: if poll.is_multiple_of(3) { 0x2000 } else { 0x0010 },
            stick_x: 20 - (poll as i8) * 6,
            stick_y: ((poll as i8) * 7).wrapping_sub(15),
        },
    }
}

#[test]
fn multi_process_ws_relay_fault_proxy_lockstep_handoff_save_sync_and_realtime_gate() {
    let relay = LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default())
        .expect("bind LocalRelayServer");
    let proxy = FaultProxy::start(
        relay.local_addr(),
        FaultProfile {
            base_delay_ms: 2,
            jitter_ms: 3,
            loss_per_mille: 0,
            drop_connection_after_chunks: None,
            seed: 0x51A7_0001,
        },
    )
    .expect("start FaultProxy");

    let tmp = tempfile::tempdir().unwrap();
    let host_profile = tmp.path().join("host-profile");
    let guest_profile = tmp.path().join("guest-profile");
    std::fs::create_dir_all(&host_profile).unwrap();
    std::fs::create_dir_all(&guest_profile).unwrap();

    // Seed distinct local disk `.sav` files on host and guest. Host pushes its
    // boot save in-memory; guest's disk `.sav` must remain completely untouched.
    let host_save_bytes = [0xDEu8, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE];
    let guest_disk_save = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    std::fs::write(host_profile.join("local.sav"), host_save_bytes).unwrap();
    std::fs::write(guest_profile.join("local.sav"), guest_disk_save).unwrap();

    let host_spec_path = tmp.path().join("host-spec.json");
    let guest_spec_path = tmp.path().join("guest-spec.json");
    let host_res_path = tmp.path().join("host-result.json");
    let guest_res_path = tmp.path().join("guest-result.json");

    let host_spec = WorkerSpec {
        role: "host".to_owned(),
        relay_url: proxy.ws_base_url(),
        invite_path: tmp.path().join("invite"),
        profile_dir: host_profile.clone(),
        result_path: host_res_path.clone(),
        host_boot_save_hex: Some(hex_str(&host_save_bytes)),
    };
    let guest_spec = WorkerSpec {
        role: "guest".to_owned(),
        relay_url: proxy.ws_base_url(),
        invite_path: tmp.path().join("invite"),
        profile_dir: guest_profile.clone(),
        result_path: guest_res_path.clone(),
        host_boot_save_hex: None,
    };
    std::fs::write(&host_spec_path, serde_json::to_vec(&host_spec).unwrap()).unwrap();
    std::fs::write(&guest_spec_path, serde_json::to_vec(&guest_spec).unwrap()).unwrap();

    let exe = std::env::current_exe().expect("current test executable");
    let host_child = Command::new(&exe)
        .args([
            "--exact",
            "multi_process_netplay_worker",
            "--ignored",
            "--nocapture",
        ])
        .env("NETPLAY_WORKER_SPEC", &host_spec_path)
        .spawn()
        .expect("spawn host child");

    let guest_child = Command::new(&exe)
        .args([
            "--exact",
            "multi_process_netplay_worker",
            "--ignored",
            "--nocapture",
        ])
        .env("NETPLAY_WORKER_SPEC", &guest_spec_path)
        .spawn()
        .expect("spawn guest child");

    let host_out = host_child.wait_with_output().expect("wait host");
    let guest_out = guest_child.wait_with_output().expect("wait guest");
    assert!(
        host_out.status.success(),
        "host child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&host_out.stdout),
        String::from_utf8_lossy(&host_out.stderr)
    );
    assert!(
        guest_out.status.success(),
        "guest child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&guest_out.stdout),
        String::from_utf8_lossy(&guest_out.stderr)
    );

    let host_res: WorkerResult =
        serde_json::from_slice(&std::fs::read(&host_res_path).unwrap()).unwrap();
    let guest_res: WorkerResult =
        serde_json::from_slice(&std::fs::read(&guest_res_path).unwrap()).unwrap();

    assert_eq!(host_res.per_poll_digests.len(), MATCH_POLLS as usize);
    assert_eq!(
        host_res.per_poll_digests, guest_res.per_poll_digests,
        "host and guest processes diverged in per-poll SimulationStateDigest"
    );
    assert_eq!(
        host_res.vi_framebuffer_sha256, guest_res.vi_framebuffer_sha256,
        "host and guest VI framebuffers diverged"
    );
    assert_eq!(
        guest_res.in_memory_boot_save_hex.as_deref(),
        Some(hex_str(&host_save_bytes).as_str()),
        "guest must receive host-pushed in-memory boot save"
    );
    assert!(
        guest_res.local_save_file_untouched,
        "guest local .sav file must never be overwritten by host-pushed save"
    );
    assert!(
        proxy.forwarded_chunks() > 0,
        "traffic must flow through the fault-injecting proxy"
    );

    drop(proxy);
    relay.shutdown();
}

#[test]
#[ignore = "invoked as isolated OS child process by multi_process_ws_relay_fault_proxy_lockstep_handoff_save_sync_and_realtime_gate"]
fn multi_process_netplay_worker() {
    let spec_path = PathBuf::from(
        std::env::var_os("NETPLAY_WORKER_SPEC").expect("NETPLAY_WORKER_SPEC must be set"),
    );
    let spec: WorkerSpec =
        serde_json::from_slice(&std::fs::read(&spec_path).unwrap()).expect("parse spec");

    let local_save_path = spec.profile_dir.join("local.sav");
    let local_save_before = std::fs::read(&local_save_path).unwrap();

    let host_save_bytes = spec.host_boot_save_hex.as_deref().map(decode_hex_simple);
    let expected_host_save = [0xDEu8, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE];
    let policy = sample_policy(Some(&expected_host_save));
    let config = handshake_config(&policy);

    let (transport, peer) = if spec.role == "host" {
        let transport =
            WsRelayTransport::connect(&spec.relay_url, RoomEntry::Create { private: true })
                .expect("create relay room");
        let room = transport.credentials().expect("the creator gets credentials");
        let key = room.join_key.as_deref().expect("a private room has a join key");
        let partial = spec.invite_path.with_extension("partial");
        std::fs::write(&partial, format!("{} {key}", room.code)).unwrap();
        std::fs::rename(&partial, &spec.invite_path).unwrap();
        (transport, NetplayPeer::Host)
    } else {
        let deadline = Instant::now() + Duration::from_secs(10);
        let invite = loop {
            match std::fs::read_to_string(&spec.invite_path) {
                Ok(invite) => break invite,
                Err(_) => assert!(Instant::now() < deadline, "the host never made a room"),
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let (code, key) = invite.split_once(' ').unwrap();
        let entry = RoomEntry::Join {
            code,
            join_key: Some(key),
        };
        let transport =
            WsRelayTransport::connect(&spec.relay_url, entry).expect("join relay room");
        (transport, NetplayPeer::Guest)
    };
    let (mut session, source) =
        LockstepNetplaySession::new(transport, peer, config, host_save_bytes)
            .expect("create lockstep session");
    session
        .complete_handshake(Duration::from_secs(5))
        .expect("complete handshake");

    let active_save = session
        .in_memory_boot_save()
        .expect("host-pushed in-memory boot save must be present")
        .to_vec();

    // Schedule deterministic mid-match controller port handoff at poll 4
    // (swapping P1 <-> P2 ownership between host and guest).
    if peer == NetplayPeer::Host {
        session
            .schedule_port_handoff(
                HANDOFF_POLL,
                PortOwnership {
                    host: ControllerPortSet::from_ports([ControllerPort::PORT_2]),
                    guest: ControllerPortSet::from_ports([ControllerPort::PORT_1]),
                },
            )
            .expect("schedule port handoff");
    }

    let started = Instant::now();
    let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE].leak();
    {
        let mut view = RdramViewMut::from_storage(&mut rdram);
        view.write_logical_bytes(RdramAddr::from_offset(SAVE_SCRATCH_ADDR), &active_save);
    }

    configure_tv_type(TvType::Ntsc);
    let mut backend = ReferenceBackend::new();
    backend
        .create(&RenderConfig::ntsc(FB_WIDTH, FB_HEIGHT))
        .unwrap();
    set_render_backend(Box::new(backend), rdram.len());
    set_controller_port_state(0, PortState::StandardControllerNoPak);
    set_controller_port_state(1, PortState::StandardControllerNoPak);
    set_controller_port_state(2, PortState::Absent);
    set_controller_port_state(3, PortState::Absent);

    let gate = AuthoritativeControllerInput::install(
        Box::new(source),
        SESSION_ID,
        config.ports,
        ControllerPollOrdinal::ZERO,
    )
    .expect("install authoritative controller input");

    GUEST_FRAMES_DONE.set(0);
    unsafe {
        boot_thread0(rdram.as_mut_ptr(), rdram.len(), netplay_synth_guest, 1, 10);
    }

    let mut next_submit_poll = 0u64;
    let mut captured_frames = 0u64;
    let mut per_poll_digests = Vec::new();
    let mut wait_fades_exercised = 0u64;
    let loop_deadline = Instant::now() + Duration::from_secs(10);

    // Pre-submit polls 0..HANDOFF_POLL; wait to see handoff ack/receipt before submitting HANDOFF_POLL..
    while captured_frames < MATCH_POLLS {
        assert!(Instant::now() < loop_deadline, "netplay worker timed out");
        session.poll_transport().expect("poll transport");

        let handoff_ready = session.ownership_at_poll(HANDOFF_POLL).host
            == ControllerPortSet::from_ports([ControllerPort::PORT_2]);
        let submit_cap = if handoff_ready {
            MATCH_POLLS
        } else {
            HANDOFF_POLL
        };
        while next_submit_poll < submit_cap {
            let poll = next_submit_poll;
            session
                .submit_local_poll(
                    poll,
                    [
                        (
                            ControllerPort::PORT_1,
                            scripted_port_input(ControllerPort::PORT_1, poll),
                        ),
                        (
                            ControllerPort::PORT_2,
                            scripted_port_input(ControllerPort::PORT_2, poll),
                        ),
                    ],
                )
                .expect("submit local poll");
            next_submit_poll += 1;
        }

        if run_one_step() {
            continue;
        }

        let done_now = GUEST_FRAMES_DONE.get();
        if done_now > captured_frames {
            assert_eq!(
                advance_virtual_time(sim_time()).controller_input_wait(),
                None
            );
            let digest = simulation_state_digest().expect("state digest");
            let poll_ord = done_now - 1;
            session
                .submit_local_digest(poll_ord, digest)
                .expect("digests must match across peers");
            per_poll_digests.push(hex_str(digest.as_bytes()));
            captured_frames = done_now;
            if captured_frames == MATCH_POLLS {
                if let Some(vi_deadline) = fn64_abi::next_vi_deadline() {
                    assert_eq!(
                        advance_virtual_time(vi_deadline).controller_input_wait(),
                        None
                    );
                }
                while run_one_step() {}
                break;
            }
        }

        let deadline = next_device_deadline().expect("next device deadline");
        let adv = advance_virtual_time(deadline);
        if adv.controller_input_wait().is_some() {
            let now = Instant::now();
            let _gain = session.audio_wait_fade_mut().update(true, now);
            wait_fades_exercised += 1;
            std::thread::sleep(Duration::from_millis(2));
        } else {
            let _ = session.audio_wait_fade_mut().update(false, Instant::now());
        }
    }

    // Drain any final peer digest messages so both sides cross-check poll 7.
    let settle_until = Instant::now() + Duration::from_millis(250);
    while Instant::now() < settle_until {
        let _ = session.poll_transport().expect("final digest cross-check");
        std::thread::sleep(Duration::from_millis(5));
    }

    let fb_bytes = RdramView::from_storage(&rdram)
        .read_logical_bytes(RdramAddr::from_offset(FB_ADDR), FB_WIDTH * FB_HEIGHT * 2);
    let vi_framebuffer_sha256 = hex_str(&Sha256::digest(&fb_bytes));
    let local_save_after = std::fs::read(&local_save_path).unwrap();
    drop(gate);

    let result = WorkerResult {
        role: spec.role,
        per_poll_digests,
        vi_framebuffer_sha256,
        in_memory_boot_save_hex: Some(hex_str(&active_save)),
        local_save_file_untouched: local_save_before == local_save_after,
        wait_fades_exercised,
        elapsed_ms: started.elapsed().as_millis() as u64,
    };
    std::fs::write(&spec.result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
}

#[test]
fn handshake_rejects_mismatched_simulation_policy_before_frame_zero() {
    let relay = LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default())
        .expect("bind relay");
    let url = relay.ws_base_url();

    let host_policy = sample_policy(None);
    let mut guest_policy = sample_policy(None);
    guest_policy.widescreen_digest_hex = "ffffffffffffffff".to_owned();

    let host_cfg = handshake_config(&host_policy);
    let guest_cfg = handshake_config(&guest_policy);

    let (host_tx, code) = create(&url, false);
    let guest_tx = join(&url, &code, None).unwrap();

    let (mut host, _) =
        LockstepNetplaySession::new(host_tx, NetplayPeer::Host, host_cfg, None).unwrap();
    let (mut guest, _) =
        LockstepNetplaySession::new(guest_tx, NetplayPeer::Guest, guest_cfg, None).unwrap();

    let h = std::thread::spawn(move || host.complete_handshake(Duration::from_secs(3)));
    let g = std::thread::spawn(move || guest.complete_handshake(Duration::from_secs(3)));

    let host_res = h.join().unwrap();
    let guest_res = g.join().unwrap();
    assert!(
        matches!(
            host_res,
            Err(NetplaySessionError::HandshakeRejected(
                HandshakeMismatch::SimulationPolicy
            ))
        ),
        "expected SimulationPolicy rejection on host, got {host_res:?}"
    );
    assert!(
        matches!(
            guest_res,
            Err(NetplaySessionError::HandshakeRejected(
                HandshakeMismatch::SimulationPolicy
            ))
        ),
        "expected SimulationPolicy rejection on guest, got {guest_res:?}"
    );
    relay.shutdown();
}

#[test]
fn one_bit_state_fault_traps_loudly_and_exports_desync_replay_bundle() {
    let relay = LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default())
        .expect("bind relay");
    let url = relay.ws_base_url();
    let policy = sample_policy(None);
    let cfg = handshake_config(&policy);

    let (host_tx, code) = create(&url, false);
    let guest_tx = join(&url, &code, None).unwrap();

    let (mut host, _) =
        LockstepNetplaySession::new(host_tx, NetplayPeer::Host, cfg, Some(vec![1, 2, 3, 4]))
            .unwrap();
    let (mut guest, _) =
        LockstepNetplaySession::new(guest_tx, NetplayPeer::Guest, cfg, None).unwrap();

    let h = std::thread::spawn(move || {
        host.complete_handshake(Duration::from_secs(3)).unwrap();
        host
    });
    let g = std::thread::spawn(move || {
        guest.complete_handshake(Duration::from_secs(3)).unwrap();
        guest
    });
    let mut host = h.join().unwrap();
    let mut guest = g.join().unwrap();

    let clean_digest = SimulationStateDigest::from_bytes([0x5A; 32]);
    let mut faulted_bytes = [0x5A; 32];
    faulted_bytes[31] ^= 0x01; // single 1-bit fault
    let faulted_digest = SimulationStateDigest::from_bytes(faulted_bytes);

    host.submit_local_digest(3, clean_digest).unwrap();
    guest.submit_local_digest(3, faulted_digest).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut trapped = None;
    while Instant::now() < deadline {
        match host.poll_transport() {
            Ok(_) => std::thread::sleep(Duration::from_millis(5)),
            Err(err @ NetplaySessionError::DesyncDetected { .. }) => {
                trapped = Some(err);
                break;
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    let Some(NetplaySessionError::DesyncDetected {
        ordinal,
        local_hex,
        remote_hex,
    }) = trapped
    else {
        panic!("1-bit state fault must trap loudly with DesyncDetected");
    };
    assert_eq!(ordinal, 3);
    assert_ne!(local_hex, remote_hex);

    let tmp = tempfile::tempdir().unwrap();
    let replay_path = tmp.path().join("desync-replay.json");
    let exported = host
        .export_desync_replay(&replay_path, ordinal, local_hex, remote_hex)
        .expect("export desync replay");
    assert_eq!(exported.desync_ordinal, 3);
    assert!(replay_path.is_file());

    relay.shutdown();
}

#[test]
fn direct_lan_transport_completes_lockstep_handshake_rtt_and_spectator_chunks() {
    let listener = DirectLanTransport::host_listen("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.local_addr().unwrap();
    let policy = sample_policy(None);
    let cfg = handshake_config(&policy);

    let h = std::thread::spawn(move || {
        let tx = DirectLanTransport::host_accept(&listener, Duration::from_secs(3)).unwrap();
        let (mut host, host_source) =
            LockstepNetplaySession::new(tx, NetplayPeer::Host, cfg, Some(vec![9, 8, 7])).unwrap();
        host.complete_handshake(Duration::from_secs(3)).unwrap();
        (host, host_source)
    });
    let tx = DirectLanTransport::connect(addr).unwrap();
    let (mut guest, _guest_source) =
        LockstepNetplaySession::new(tx, NetplayPeer::Guest, cfg, None).unwrap();
    guest.complete_handshake(Duration::from_secs(3)).unwrap();
    let (mut host, _host_source) = h.join().unwrap();

    assert_eq!(guest.in_memory_boot_save(), Some(&[9, 8, 7][..]));

    // Exercise live RTT ping/pong over Direct LAN.
    host.send_ping().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while host.rtt_ms().is_none() && Instant::now() < deadline {
        guest.poll_transport().unwrap();
        host.poll_transport().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(host.rtt_ms().is_some(), "expected RTT measurement via ping/pong");

    // Exchange 2 polls and verify boot-from-start spectator replay chunk carries both.
    for poll in 0..2u64 {
        host.submit_local_poll(
            poll,
            [(ControllerPort::PORT_1, scripted_port_input(ControllerPort::PORT_1, poll))],
        )
        .unwrap();
        guest
            .submit_local_poll(
                poll,
                [(ControllerPort::PORT_2, scripted_port_input(ControllerPort::PORT_2, poll))],
            )
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while host.committed_history().len() < 2 && Instant::now() < deadline {
        host.poll_transport().unwrap();
        guest.poll_transport().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.committed_history().len(), 2);
    let chunk = host.build_spectator_chunk(0);
    let encoded = chunk.encode();
    let decoded = fn64_relay_local::NetplayEnvelope::decode(&encoded).unwrap();
    match decoded {
        fn64_relay_local::NetplayEnvelope::SpectatorReplayChunk {
            start_ordinal,
            encoded_bundles,
        } => {
            assert_eq!(start_ordinal, 0);
            assert_eq!(encoded_bundles.len(), 2);
        }
        other => panic!("expected SpectatorReplayChunk, got {other:?}"),
    }
}

#[test]
fn multi_room_memory_bound_soak_enforces_caps_tokens_and_idle_ttl() {
    let cfg = RelayConfig {
        max_rooms: 3,
        max_peers_per_room: 2,
        max_payload_bytes: 2048,
        max_conns_per_ip: 12,
        max_msgs_per_sec: 240,
        idle_room_ttl: Duration::from_millis(80),
        ..RelayConfig::default()
    };
    let clock = ManualClock::new();
    let relay =
        LocalRelayServer::bind_with_clock("127.0.0.1:0".parse().unwrap(), cfg, Arc::new(clock.clone()))
            .unwrap();
    let url = relay.ws_base_url();

    // Open 3 rooms (reaches `max_rooms == 3`).
    let (r1, code) = create(&url, true);
    let key = r1.credentials().unwrap().join_key.clone().unwrap();
    let (r2, _) = create(&url, true);
    let (r3, _) = create(&url, false);
    assert_eq!(relay.metrics().active_rooms, 3);

    // A 4th room must be rejected loudly, and so must a wrong join key.
    let over_cap = WsRelayTransport::connect(&url, RoomEntry::Create { private: false });
    assert_eq!(over_cap.err().unwrap().refused_status(), Some(503));
    for key in [None, Some("wrong")] {
        let refused = join(&url, &code, key).err().unwrap();
        assert_eq!(refused.refused_status(), Some(403));
    }

    // A loaded host can spend longer than the TTL on the connects above. Rooms age only by the
    // relay's clock, so that wall time must not evict room 1 before its valid join.
    std::thread::sleep(Duration::from_millis(100));
    relay.sweep_idle_now();
    assert_eq!(relay.metrics().active_rooms, 3);

    // Valid join fills room 1 to `max_peers_per_room == 2`; 3rd peer must be rejected.
    let g1 = join(&url, &code, Some(&key)).unwrap();
    let over_peers = join(&url, &code, Some(&key)).err().unwrap();
    assert_eq!(over_peers.refused_status(), Some(409));

    // Move past `idle_room_ttl` and force sweep: all idle rooms evicted cleanly.
    clock.advance(Duration::from_millis(120));
    relay.sweep_idle_now();
    assert_eq!(relay.metrics().active_rooms, 0);
    assert_eq!(relay.metrics().active_peers, 0);

    drop((r1, r2, r3, g1));
    relay.shutdown();
}

fn decode_hex_simple(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let s = std::str::from_utf8(pair).unwrap();
            u8::from_str_radix(s, 16).unwrap()
        })
        .collect()
}
