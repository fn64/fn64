//! ROM-free, separate-process differential over real UDP and raw Joybus polls.

#[allow(dead_code)]
#[path = "../src/netplay.rs"]
mod netplay;
#[cfg(feature = "runtime-rom")]
#[allow(dead_code)]
#[path = "../src/native_program.rs"]
mod native_program;

use std::fs::{self, File};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use fn64_runtime::multiplayer::transport::{
    LoopbackUdpTransport, UdpTransportError, UdpTransportEvent,
};
use fn64_runtime::multiplayer::wire::{
    DisconnectReason, HandshakeMismatch, NetplayPeer, SimulationPolicyDigest,
};
use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use fn64_runtime::{ContInput, ControllerPort, Rdram, RdramAddr, TvType};
use netplay::{AdvanceDisposition, NetplayCliRaw, NetplayError, NetplaySession, NetplayStatus};

const SESSION: &str = "3e798419367f499392674c014410c6e7";
const POLLS: u64 = 64;
const DIVERGENT_POLL: u64 = 20;
const DELAY: u64 = 2;
const TIMEOUT: Duration = Duration::from_secs(15);

fn publish(path: &Path, payload: &str) {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, payload).unwrap();
    fs::rename(temporary, path).unwrap();
}

fn pace_until<T>(deadline: Instant, mut poll: impl FnMut() -> Option<T>) -> T {
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "netplay soak deadline expired");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn wait_for_file(path: &Path, deadline: Instant) -> String {
    pace_until(deadline, || match fs::read_to_string(path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => panic!("read {}: {error}", path.display()),
    })
}

/// What a peer's executable carries. The lane follows from the shell's own
/// `native_program::select`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Build {
    Nothing,
    Resident,
    Overlays,
    /// Started with `--no-native`.
    OverlaysRefused,
    OverlaysOfAnotherRom,
    /// A build from before the lanes had names of their own.
    Legacy,
}

const BUILDS: [Build; 6] = [
    Build::Nothing,
    Build::Resident,
    Build::Overlays,
    Build::OverlaysRefused,
    Build::OverlaysOfAnotherRom,
    Build::Legacy,
];

/// The policy digest (v3, block timing) that this fixture's settings had on the
/// retired "native" lane. Frozen: that name is gone from the source.
const LEGACY_POLICY: &str = "0d63cd0e3d66b82943f4a5b22ed5d301cb3b1e84e4c288fad5da6138eacddc14";

impl Build {
    /// There are no native builds without `runtime-rom`.
    #[cfg(not(feature = "runtime-rom"))]
    fn lane(self) -> netplay::ExecutionLane {
        assert_eq!(self, Self::Nothing);
        netplay::ExecutionLane::Dynamic
    }

    #[cfg(feature = "runtime-rom")]
    fn lane(self) -> netplay::ExecutionLane {
        use native_program::NativeCode;
        let (code, digest) = match self {
            Self::Nothing | Self::Legacy => (None, [0; 32]),
            Self::Resident => (Some(NativeCode::Resident), [0; 32]),
            Self::Overlays | Self::OverlaysRefused => {
                (Some(NativeCode::ResidentAndOverlays), [0; 32])
            }
            Self::OverlaysOfAnotherRom => (Some(NativeCode::ResidentAndOverlays), [1; 32]),
        };
        if let Some(code) = code {
            native_program::install(digest, code, synthetic_program);
        }
        let (program, lane) =
            native_program::select(&"00".repeat(32), self != Self::OverlaysRefused);
        assert_eq!(
            program.is_some(),
            matches!(self, Self::Resident | Self::Overlays)
        );
        lane
    }
}

#[cfg(feature = "runtime-rom")]
fn synthetic_program() -> fn64_session::GeneratedProgram {
    use fn64_cpu_runtime::{BankId, CodeBank, GuestPc, ProgramArtifactIdentity};
    fn64_session::GeneratedProgram {
        timing_revision: fn64_runtime::TimingRevision::PLAY,
        rom_digest: [0; 32],
        code: CodeBank::new(BankId::new(1), GuestPc::new(0x8000_0400), vec![0]).unwrap(),
        runner: |_, _, _, _| unreachable!("nothing executes in this fixture"),
        artifact: ProgramArtifactIdentity::new([1; 32]),
    }
}

#[derive(Clone, Copy)]
enum Scenario {
    Match,
    ZeroDelay,
    HandshakeMismatch,
    Builds {
        host: Build,
        guest: Build,
    },
    Desync,
}

impl Scenario {
    fn name(self) -> String {
        match self {
            Self::Match => "match".into(),
            Self::ZeroDelay => "zero-delay".into(),
            Self::HandshakeMismatch => "mismatch".into(),
            Self::Builds { host, guest } => format!("{host:?}+{guest:?}"),
            Self::Desync => "desync".into(),
        }
    }

    fn poll_count(self) -> u64 {
        if matches!(self, Self::ZeroDelay | Self::Builds { .. }) {
            8
        } else {
            POLLS
        }
    }

    fn delay(self) -> u64 {
        if matches!(self, Self::ZeroDelay) {
            0
        } else {
            DELAY
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "match" => Self::Match,
            "zero-delay" => Self::ZeroDelay,
            "mismatch" => Self::HandshakeMismatch,
            "desync" => Self::Desync,
            _ => {
                let build = |name: &str| {
                    BUILDS
                        .into_iter()
                        .find(|build| format!("{build:?}") == name)
                        .unwrap_or_else(|| panic!("unknown soak scenario {raw}"))
                };
                let (host, guest) = raw.split_once('+').unwrap_or((raw, raw));
                Self::Builds {
                    host: build(host),
                    guest: build(guest),
                }
            }
        }
    }
}

fn sample(opening: u64, port: ControllerPort) -> ContInput {
    let index = port.wire_index();
    ContInput {
        button: (0x1010 + opening as u16) ^ (0x8000 >> index),
        stick_x: (opening as i8).wrapping_mul(13).wrapping_add(index as i8),
        stick_y: (opening as i8).wrapping_mul(-7).wrapping_sub(index as i8),
    }
}

const JOYBUS_PACKET: u32 = 0x100;

fn start_raw_si_dma(rdram: &mut Rdram, to_pif: bool) -> u64 {
    let mut ctx = fn64_abi::RecompContext::zeroed();
    ctx.r4 = u64::from(to_pif);
    ctx.r5 = u64::from(RdramAddr::from_offset(JOYBUS_PACKET).to_kseg0());
    // SAFETY: ctx and the registered RDRAM allocation remain live through
    // the DMA and every subsequent poll.
    unsafe { fn64_abi::__osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
    fn64_abi::next_device_deadline().expect("raw SI DMA scheduled a completion")
}

/// Write the two-port read-buttons frame once, as libultra does; the PIF only
/// parses it here and runs it at every later read DMA.
fn write_joybus_frame(rdram: &mut Rdram) {
    let mut pif = [0u8; 64];
    pif[..3].copy_from_slice(&[1, 4, 1]);
    pif[7..10].copy_from_slice(&[1, 4, 1]);
    pif[14] = 0xfe;
    pif[63] = 1;
    rdram.dma_write_bytes(JOYBUS_PACKET as usize, &pif);
    let deadline = start_raw_si_dma(rdram, true);
    let advance = fn64_abi::advance_virtual_time(deadline);
    assert!(
        advance.controller_input_wait().is_none(),
        "a PIF write only parses its frame"
    );
}

fn start_joybus_poll(rdram: &mut Rdram) -> u64 {
    start_raw_si_dma(rdram, false)
}

fn apply_joybus_response(rdram: &mut Rdram, poll: u64, delay: u64, inject_divergence: bool) {
    let response = fn64_abi::device_evidence_snapshot().pif_ram;
    let mut bytes = [0; 8];
    for (port, offset) in [(ControllerPort::PORT_1, 3), (ControllerPort::PORT_2, 10)] {
        let pad = poll
            .checked_sub(delay)
            .map_or_else(ContInput::default, |opening| sample(opening, port));
        let [hi, lo] = pad.button.to_be_bytes();
        let received = &response[offset..offset + 4];
        assert_eq!(received, [hi, lo, pad.stick_x as u8, pad.stick_y as u8]);
        bytes[port.index() * 4..][..4].copy_from_slice(received);
    }
    if inject_divergence {
        bytes[0] ^= 1;
    }
    rdram.dma_write_bytes(0x1000 + poll as usize * bytes.len(), &bytes);
}

fn run_fixture(
    session: &mut NetplaySession,
    scenario: Scenario,
    guest: bool,
    rdram: &mut Rdram,
    deadline: Instant,
    host_waiting: &Path,
) -> Result<(), NetplayError> {
    let mut opening = 0;
    let mut advance_to = None;
    let mut samples = 0;
    let mut waits = 0;
    let owned = session.config().local_ports();
    let polls = scenario.poll_count();
    let mut take_sample = |opening, port| {
        assert!(owned.contains(port), "sampled an unowned port: {port:?}");
        samples += 1;
        sample(opening, port)
    };
    write_joybus_frame(rdram);
    loop {
        assert!(
            Instant::now() < deadline,
            "poll loop deadline at ordinal {opening}"
        );
        let status = session.poll_network(Instant::now(), |port| take_sample(opening, port))?;
        if session.matched_polls() == polls {
            break;
        }
        let at_divergence = matches!(scenario, Scenario::Desync) && opening > DIVERGENT_POLL;
        if status != NetplayStatus::Ready
            || (guest && matches!(scenario, Scenario::Match) && !host_waiting.try_exists().unwrap())
            || at_divergence
            || opening == polls
        {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }

        let target = *advance_to.get_or_insert_with(|| {
            let noise = if guest { 0xf00d } else { 0xcafe };
            fn64_abi::set_controller_state(0, noise ^ opening as u16, -111, 112);
            fn64_abi::set_controller_state(1, !noise ^ opening as u16, 78, -79);
            start_joybus_poll(rdram)
        });
        let advance = fn64_abi::advance_virtual_time(target);
        if advance.controller_input_wait().is_some() {
            waits += 1;
            // Guest services UDP but holds its first simulated poll until
            // the host runs out of startup data. This forces the wait
            // without relying on the relative speed of the two processes.
            if !guest && matches!(scenario, Scenario::Match) && opening == DELAY + 1 {
                publish(host_waiting, "");
            }
            assert_eq!(session.committed_polls(), opening);
            assert_eq!(
                session.on_after_advance(|_| panic!("an SI wait resampled input"))?,
                AdvanceDisposition::Stalled
            );
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }

        assert_eq!(
            fn64_abi::last_committed_controller_poll()
                .unwrap()
                .ordinal
                .get(),
            opening
        );
        apply_joybus_response(
            rdram,
            opening,
            scenario.delay(),
            guest && matches!(scenario, Scenario::Desync) && opening == DIVERGENT_POLL,
        );
        let committed = opening;
        opening += 1;
        session.on_after_advance(|port| take_sample(opening, port))?;
        advance_to = None;
        let digest = session
            .last_local_digest()
            .expect("new poll captured its digest");
        println!("POLL {committed} {}", netplay::hex(digest.as_bytes()));
    }

    assert_eq!(samples, (polls + 1) * owned.len() as u64);
    let final_digest = fn64_abi::simulation_state_digest().unwrap();
    assert_eq!(Some(final_digest), session.last_local_digest());
    println!(
        "FINAL {} {}",
        session.committed_polls(),
        netplay::hex(final_digest.as_bytes())
    );
    println!("WAITS {waits} SENT {}", session.stats().sent);
    Ok(())
}

#[test]
fn netplay_soak_child_worker() {
    let Ok(role) = std::env::var("FN64_NETPLAY_SOAK_ROLE") else {
        return;
    };
    let guest = role == "guest";
    assert!(guest || role == "host");
    let other = if guest { "host" } else { "guest" };
    let scenario = Scenario::parse(&std::env::var("FN64_NETPLAY_SOAK_SCENARIO").unwrap());
    let events = PathBuf::from(std::env::var_os("FN64_NETPLAY_SOAK_DIR").unwrap());
    let deadline = Instant::now() + TIMEOUT;

    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let bind = socket.local_addr().unwrap();
    let stagger = guest && matches!(scenario, Scenario::Match);
    if stagger && cfg!(any(target_os = "macos", target_os = "linux")) {
        // Connected UDP filters by source. Reserve the port but let the OS
        // refuse host traffic until the guest connects to its real peer.
        socket.connect(bind).unwrap();
    }
    publish(&events.join(format!("{role}.addr")), &bind.to_string());
    let peer: SocketAddr = wait_for_file(&events.join(format!("{other}.addr")), deadline)
        .parse()
        .unwrap();
    if stagger {
        wait_for_file(&events.join("host.offering"), deadline);
        // Exceed the old 12 * 25 ms = 300 ms transport offer ceiling to prove
        // the shell retry policy honors --netplay-handshake-timeout-ms.
        std::thread::sleep(Duration::from_millis(360));
    }
    let extra = if matches!(scenario, Scenario::ZeroDelay) {
        "delay = 0\ncapacity = 2\nhost-ports = \"1,2\"\nguest-ports = \"none\"\n"
    } else {
        ""
    };
    let raw: NetplayCliRaw = toml::from_str(&format!(
        "role = {role:?}\nbind = \"{bind}\"\npeer = \"{peer}\"\nsession = {SESSION:?}\n{extra}"
    ))
    .unwrap();
    let config = raw.resolve(None).unwrap().unwrap();
    let mut rdram = Rdram::new(DEFAULT_RDRAM_SIZE);
    // SAFETY: rdram stays live through the fixture and the session's teardown.
    unsafe { fn64_abi::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    let build = match scenario {
        Scenario::Builds { host, guest: other } => [host, other][usize::from(guest)],
        _ => Build::Nothing,
    };
    let settings = netplay::SimulationSettings {
        title_digest: Some(
            [u8::from(guest && matches!(scenario, Scenario::HandshakeMismatch)); 32],
        ),
        ports: config.ports(),
        controller_pak: false,
        lane: build.lane(),
        renderer: "none",
        boot_policy: &[],
        rdp_retirement: fn64_abi::rdp_retirement_policy(),
        mod_profile_sim_policy: None,
    };
    let handshake = config.handshake(fn64_net::SemanticIdentity {
        rom_sha256: [0; 32],
        tv_type: TvType::Ntsc,
        save_type: netplay::save_type_mode(fn64_boot_harness::CartridgeSaveChip::None),
        simulation_settings: if build == Build::Legacy {
            SimulationPolicyDigest::from_bytes(netplay::parse_hex(LEGACY_POLICY).unwrap())
        } else {
            settings.digest()
        },
    });
    let mut session = NetplaySession::install_with_socket(socket, config, handshake).unwrap();
    if !guest && matches!(scenario, Scenario::Match) {
        assert_eq!(
            session
                .poll_network(Instant::now(), |_| panic!(
                    "sampled before the guest handshake"
                ))
                .unwrap(),
            NetplayStatus::Handshaking
        );
        assert_eq!(session.stats().sent, 1);
        publish(&events.join("host.offering"), "");
    }
    let result = run_fixture(
        &mut session,
        scenario,
        guest,
        &mut rdram,
        deadline,
        &events.join("host.waiting"),
    );
    if result.is_ok() {
        publish(&events.join(format!("{role}.matched")), "");
        // A local match can precede the local digest's first transmission.
        // Drive UDP until both peers have compared every report.
        pace_until(deadline, || {
            if events
                .join(format!("{other}.matched"))
                .try_exists()
                .unwrap()
            {
                return Some(());
            }
            session
                .poll_network(Instant::now(), |_| panic!("finished peer resampled input"))
                .unwrap();
            None
        });
    }
    match &result {
        Ok(()) => {}
        Err(NetplayError::Transport(UdpTransportError::HandshakeRejected(
            HandshakeMismatch::SimulationPolicy,
        ))) => {
            eprintln!("HandshakeRejected SimulationPolicy");
        }
        Err(error) => eprintln!("{error}"),
    }
    println!("COMMITTED {}", session.committed_polls());
    // Keep both UDP sockets bound until the peer has consumed the terminal
    // digest (or rejection) and emitted its own result.
    publish(&events.join(format!("{role}.done")), "");
    wait_for_file(&events.join(format!("{other}.done")), deadline);
    if result.is_err() {
        std::process::exit(1);
    }
    session.shutdown(DisconnectReason::Finished);
    drop(session);
    fn64_abi::prepare_process_exit();
}

struct Worker {
    child: Child,
    log: PathBuf,
}

impl Worker {
    fn start(role: &str, scenario: Scenario, directory: &Path) -> Self {
        let log = directory.join(format!("{role}.log"));
        let output = File::create(&log).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "netplay_soak_child_worker", "--nocapture"])
            .env("FN64_NETPLAY_SOAK_ROLE", role)
            .env("FN64_NETPLAY_SOAK_SCENARIO", scenario.name())
            .env("FN64_NETPLAY_SOAK_DIR", directory)
            .stdout(Stdio::from(output.try_clone().unwrap()))
            .stderr(Stdio::from(output))
            .spawn()
            .unwrap();
        Self { child, log }
    }

    fn collect(&mut self, deadline: Instant) -> (ExitStatus, String) {
        let status = pace_until(deadline, || self.child.try_wait().unwrap());
        (status, fs::read_to_string(&self.log).unwrap())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn run_pair(scenario: Scenario) -> [(ExitStatus, String); 2] {
    let temp = tempfile::tempdir().unwrap();
    let deadline = Instant::now() + TIMEOUT + Duration::from_secs(2);
    let mut host = Worker::start("host", scenario, temp.path());
    if matches!(scenario, Scenario::Match) {
        wait_for_file(&temp.path().join("host.addr"), deadline);
        std::thread::sleep(Duration::from_millis(60));
    }
    let mut guest = Worker::start("guest", scenario, temp.path());
    [host.collect(deadline), guest.collect(deadline)]
}

fn assert_matching_trace(results: &[(ExitStatus, String); 2], count: u64) {
    let mut traces = Vec::new();
    for (status, log) in results {
        assert!(status.success(), "{results:#?}");
        let polls: Vec<_> = log
            .lines()
            .filter(|line| line.starts_with("POLL "))
            .collect();
        assert_eq!(polls.len() as u64, count, "{log}");
        for (index, line) in polls.iter().enumerate() {
            let ordinal = format!("POLL {index} ");
            let digest = line.strip_prefix(&ordinal).unwrap();
            assert!(netplay::parse_hex::<32>(digest).is_some(), "{line}");
        }
        let final_line = log.lines().find(|line| line.starts_with("FINAL ")).unwrap();
        assert!(final_line.starts_with(&format!("FINAL {count} ")));
        assert_eq!(
            final_line.split_whitespace().last(),
            polls.last().unwrap().split_whitespace().last()
        );
        traces.push((polls, final_line));
    }
    assert_eq!(traces[0], traces[1]);
}
#[test]
fn two_process_loopback_udp_soak_64_polls_matches_every_digest() {
    let results = run_pair(Scenario::Match);
    assert_matching_trace(&results, POLLS);
    let host_waits: u64 = results[0]
        .1
        .lines()
        .find_map(|line| {
            line.strip_prefix("WAITS ")
                .map(|line| line.split_whitespace().next().unwrap().parse().unwrap())
        })
        .unwrap();
    assert!(
        host_waits > 0,
        "host never exercised an authoritative SI input wait"
    );
}

#[test]
fn two_process_zero_delay_with_a_peer_that_owns_no_ports() {
    let scenario = Scenario::ZeroDelay;
    assert_matching_trace(&run_pair(scenario), scenario.poll_count());
}

fn assert_refused(scenario: Scenario) {
    for (status, log) in run_pair(scenario) {
        let name = scenario.name();
        assert_eq!(status.code(), Some(1), "{name}: {log}");
        assert!(
            log.contains("HandshakeRejected SimulationPolicy"),
            "{name}: {log}"
        );
        assert!(log.contains("COMMITTED 0"), "{name}: {log}");
    }
}

#[test]
fn two_process_loopback_handshake_mismatch_fails_loudly() {
    assert_refused(Scenario::HandshakeMismatch);
}

#[cfg(feature = "runtime-rom")]
#[test]
fn only_players_with_the_same_native_code_are_matched() {
    use Build::{Legacy, Nothing, Overlays, OverlaysOfAnotherRom, OverlaysRefused, Resident};
    std::thread::scope(|scope| {
        for (host, guest) in [
            (Resident, Resident),
            (Overlays, Overlays),
            (Nothing, OverlaysRefused),
            (Nothing, OverlaysOfAnotherRom),
        ] {
            scope.spawn(move || {
                let scenario = Scenario::Builds { host, guest };
                assert_matching_trace(&run_pair(scenario), scenario.poll_count());
            });
        }
        for (host, guest) in [
            (Resident, Overlays),
            (Nothing, Resident),
            (Nothing, Overlays),
            (Legacy, Resident),
            (Legacy, Overlays),
        ] {
            scope.spawn(move || assert_refused(Scenario::Builds { host, guest }));
        }
    });
}

#[test]
fn two_process_loopback_desync_injection_halts_both_processes_at_exact_ordinal() {
    let results = run_pair(Scenario::Desync);
    let digests: Vec<_> = results
        .iter()
        .map(|(status, log)| {
            assert_eq!(status.code(), Some(1), "{log}");
            assert!(log.contains("COMMITTED 21"), "{log}");
            let report = log
                .lines()
                .find_map(|line| line.strip_prefix("LockstepDesyncError poll=20 local="))
                .unwrap_or_else(|| panic!("missing exact desync diagnostic: {log}"));
            let (local, remote) = report.split_once(" remote=").unwrap();
            let local = netplay::parse_hex::<32>(local).unwrap();
            let remote = netplay::parse_hex::<32>(remote).unwrap();
            assert_ne!(local, remote);
            (local, remote)
        })
        .collect();
    assert_eq!(digests[0], (digests[1].1, digests[1].0));
}

/// The guest acknowledges the host's whole startup and then never runs again.
/// Synthetic time makes the bound exact.
#[test]
fn a_guest_that_dies_after_acknowledging_ends_the_host_session() {
    let sockets = [(); 2].map(|()| UdpSocket::bind("127.0.0.1:0").unwrap());
    let [bind, peer] = sockets.each_ref().map(|socket| socket.local_addr().unwrap());
    let raw: NetplayCliRaw = toml::from_str(&format!(
        "role = \"host\"\nbind = \"{bind}\"\npeer = \"{peer}\"\nsession = {SESSION:?}\n"
    ))
    .unwrap();
    let config = raw.resolve(None).unwrap().unwrap();
    let handshake = config.handshake(fn64_net::SemanticIdentity {
        rom_sha256: [0; 32],
        tv_type: TvType::Ntsc,
        save_type: fn64_net::SaveTypeMode::None,
        simulation_settings: SimulationPolicyDigest::from_bytes([0; 32]),
    });
    let [host_socket, guest_socket] = sockets;
    let mut host = NetplaySession::install_with_socket(host_socket, config, handshake).unwrap();
    let (mut guest, _source) =
        LoopbackUdpTransport::connect(guest_socket, bind, NetplayPeer::Guest, handshake).unwrap();

    let retry = Duration::from_millis(25);
    let mut now = Instant::now();
    let mut quiet = 0;
    // Once established, the guest only answers; the host has nothing pending
    // when several rounds pass with no new traffic from it.
    while quiet < 5 {
        if !guest.is_established() {
            guest.tick().unwrap();
        }
        let sent = host.stats().sent;
        host.poll_network(now, |_| ContInput::default()).unwrap();
        std::thread::sleep(Duration::from_millis(1));
        while guest.receive().unwrap() != UdpTransportEvent::Idle {}
        std::thread::sleep(Duration::from_millis(1));
        let settled = host.is_established() && guest.is_established();
        quiet = if settled && host.stats().sent == sent { quiet + 1 } else { 0 };
        now += retry;
    }

    let silent_from = now;
    let error = loop {
        assert!(now - silent_from <= Duration::from_secs(6), "the host hung");
        match host.poll_network(now, |_| ContInput::default()) {
            Ok(_) => now += retry,
            Err(error) => break error,
        }
    };
    assert!(
        matches!(
            error,
            NetplayError::Transport(UdpTransportError::PeerSilent { .. })
        ),
        "{error}"
    );
    assert!(now - silent_from >= Duration::from_secs(4));
    assert!(matches!(
        host.poll_network(now, |_| ContInput::default()),
        Err(NetplayError::Stopped)
    ));
    let farewell = loop {
        if let Err(error) = guest.receive() {
            break error;
        }
    };
    assert!(matches!(
        farewell,
        UdpTransportError::Disconnected(DisconnectReason::RetryLimit)
    ));
}

fn shell(args: &[&str]) -> Output {
    let profile = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_fn64"))
        .arg("--profile-dir")
        .arg(profile.path())
        .args(args)
        .env_remove("FN64_WM2000_CAPTURE_DIR")
        .env_remove("FN64_INPUT_PROBE")
        .output()
        .unwrap()
}

const CLI: [&str; 8] = [
    "--netplay-role",
    "host",
    "--netplay-bind",
    "127.0.0.1:7000",
    "--netplay-peer",
    "127.0.0.1:7001",
    "--netplay-session",
    SESSION,
];

#[test]
fn netplay_cli_print_config_includes_resolved_netplay() {
    let output = shell(&[CLI.as_slice(), &["--print-config"]].concat());
    assert!(output.status.success(), "{:?}", output);
    let config: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
    let netplay = &config["netplay"];
    assert_eq!(netplay["role"].as_str(), Some("host"));
    assert_eq!(netplay["bind"].as_str(), Some("127.0.0.1:7000"));
    assert_eq!(netplay["peer"].as_str(), Some("127.0.0.1:7001"));
    assert_eq!(netplay["session"].as_str(), Some(SESSION));
    assert_eq!(netplay["delay"].as_integer(), Some(2));
    assert_eq!(netplay["capacity"].as_integer(), Some(8));
    assert_eq!(netplay["host-ports"].as_str(), Some("1"));
    assert_eq!(netplay["guest-ports"].as_str(), Some("2"));
    assert_eq!(netplay["retry-ms"].as_integer(), Some(25));
    assert_eq!(netplay["handshake-timeout-ms"].as_integer(), Some(10_000));
}

#[test]
fn print_config_round_trips_a_relay_only_config_with_or_without_session_flags() {
    let profile = tempfile::tempdir().unwrap();
    let path = profile.path().join("fn64.toml");
    let relay = "wss://relay.example";
    std::fs::write(&path, format!("[netplay]\nrelay-url = \"{relay}\"\n")).unwrap();
    let print = ["--config", path.to_str().unwrap(), "--print-config"];

    for (args, session_keys) in [(&[][..], 0), (CLI.as_slice(), 10)] {
        let output = shell(&[args, print.as_slice()].concat());
        assert!(output.status.success(), "{output:?}");
        let printed = std::str::from_utf8(&output.stdout).unwrap();
        let config: toml::Value = toml::from_str(printed).unwrap();
        let netplay = config["netplay"].as_table().unwrap();
        assert_eq!(netplay["relay-url"].as_str(), Some(relay));
        assert_eq!(netplay.len(), 1 + session_keys);
    }
}

fn assert_cli_rejected(args: &[&str], diagnostic: &str) {
    let output = shell(args);
    assert_eq!(output.status.code(), Some(2), "{:?}", output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(diagnostic),
        "{:?}",
        output
    );
}

#[test]
fn netplay_cli_rejects_partial_configuration() {
    assert_cli_rejected(&["--netplay-role", "host"], "--netplay-bind is required");
}

#[cfg(not(fn64_game_linked))]
#[test]
fn unlinked_cli_omits_linked_capture_settings() {
    for arg in ["--help", "--print-config"] {
        let output = shell(&[arg]);
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("-capture-dir"));
    }
}

#[test]
fn netplay_cli_rejects_alternate_launch_modes() {
    for other in [
        &["--controller-replay", "foo"][..],
        &["--debug-ui"],
        &["--record-flight", "flight.json"],
        &["--replay-flight", "flight.json"],
        &["--demo"],
        &["--settings"],
        &["--input-probe", "Enter"],
        #[cfg(fn64_game_linked)]
        &["--wm2000-capture-dir", "foo"],
        &["--export-app-identity", "foo"],
    ] {
        assert_cli_rejected(
            &[CLI.as_slice(), other].concat(),
            &format!("cannot be combined with {}", other[0]),
        );
    }
}

#[test]
fn incomplete_flight_cli_flags_fail_loudly() {
    #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
    assert_cli_rejected(&["--record-flight", "flight.json"], "--record-flight needs");
    #[cfg(any(not(feature = "play-recording"), fn64_game_linked))]
    assert_cli_rejected(
        &["--record-flight", "flight.json"],
        "--record-flight is not yet wired",
    );
    assert_cli_rejected(
        &["--replay-flight", "flight.json"],
        "--replay-flight is not yet wired",
    );
    assert_cli_rejected(
        &["--export-video", "out.mp4"],
        "--export-video requires --replay-flight",
    );
    assert_cli_rejected(
        &["--replay-flight", "flight.json", "--export-video", "out.avi"],
        "unsupported video container",
    );
    #[cfg(not(fn64_game_linked))]
    assert_cli_rejected(
        &["--replay-flight", "flight.json", "--export-video", "out.mp4"],
        "--export-video requires a linked game",
    );
}

#[test]
fn netplay_cli_rejects_non_loopback_peer() {
    let mut args = CLI;
    args[5] = "192.168.1.5:7000";
    assert_cli_rejected(&args, "--netplay-peer must be a loopback socket address");
}

#[cfg(not(fn64_game_linked))]
#[test]
fn netplay_cli_reports_the_missing_game_source() {
    #[cfg(fn64_runtime_rom)]
    assert_cli_rejected(&CLI, "--netplay-* requires --rom");
    #[cfg(not(fn64_runtime_rom))]
    assert_cli_rejected(&CLI, "--netplay-* requires a linked game");
}
