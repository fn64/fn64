//! Four apps in one relay room, each supervising a real runner process.
//!
//! The runners are this test binary, re-run as [`fake_runner`]: the real
//! `FN64NP01` transport and digest tracker around a hash chain that stands in
//! for the game, so no ROM is involved. Any input that differs or arrives at
//! another poll changes every later digest.

use fn64_net::room::{
    BootSave, ChatText, ENVELOPE_MAGIC, GameHost, GameRef, GameTitle, Hex, Invite,
    MAX_CONTROL_BYTES, MatchOutcome, MatchPhase, RomStatus, RoomClient, RoomCommand, RoomConfig,
    RoomLinkClient, RoomMessage, RoomTarget, RoomView, RunnerSpec, SaveKind, Seat, StartBlock,
};
use fn64_net::{IdentityField, SaveTypeMode, SemanticIdentity};
use fn64_relay_local::{
    FaultProfile, FaultProxy, LocalRelayServer, RelayConfig, RelayEvent, RoomEntry,
    WsRelayTransport,
};
use fn64_runtime::multiplayer::transport::{
    LoopbackUdpTransport, UdpRetryPolicy, UdpTransportError, UdpTransportEvent,
};
use fn64_runtime::multiplayer::wire::{
    HandshakeConfig, NETPLAY_PROTOCOL_VERSION, NetplayPeer, PortOwnership, SimulationPolicyDigest,
};
use fn64_runtime::multiplayer::{InputPollRequest, LockstepDigestTracker, LockstepPollDigest};
use fn64_runtime::{
    ContInput, ControllerInputSource, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
    InputBundle, InputDelay, NetplaySessionId, SimulationStateDigest, TvType,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::UdpSocket;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ROM: [u8; 32] = [0x5A; 32];
const RUNNER_JOB_FILE: &str = "ROOM_TEST_RUNNER_JOB_FILE";

#[derive(Serialize, Deserialize)]
struct Job {
    netplay_args: Vec<String>,
    saves: Vec<Vec<u8>>,
    policy: u8,
    polls: u64,
    out: PathBuf,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Played {
    matched_polls: u64,
    final_state: String,
    /// First poll of each port's final run of idle input, if it has one.
    idle_from: [Option<u64>; 4],
}

fn write_whole(path: &Path, bytes: &[u8]) {
    let partial = path.with_extension("partial");
    std::fs::write(&partial, bytes).unwrap();
    std::fs::rename(partial, path).unwrap();
}

/// Never idle, and different for every port and poll.
fn scripted(port: ControllerPort, poll: u64) -> ContInput {
    let hash = Sha256::digest([poll.to_le_bytes(), [port.index() as u8; 8]].concat());
    ContInput {
        button: u16::from_le_bytes([hash[0], hash[1]]) | 0x8000,
        stick_x: hash[2] as i8,
        stick_y: hash[3] as i8,
    }
}

#[test]
#[ignore = "runner process started by the tests in this file"]
fn fake_runner() {
    let path = std::env::var_os(RUNNER_JOB_FILE).expect("started by a test");
    let job: Job = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let option = |name: &str| {
        let at = job.netplay_args.iter().position(|arg| arg == name).unwrap();
        job.netplay_args[at + 1].as_str()
    };
    let ports = |name| {
        let list = option(name).split(',').filter(|port| *port != "none");
        ControllerPortSet::from_ports(
            list.map(|port| Seat::from_number(port.parse().unwrap()).unwrap().port()),
        )
    };
    let session = fn64_net::parse_hex(option("--netplay-session")).unwrap();
    let ownership = PortOwnership {
        host: ports("--netplay-host-ports"),
        guest: ports("--netplay-guest-ports"),
    };
    let identity = SemanticIdentity {
        rom_sha256: ROM,
        tv_type: TvType::Ntsc,
        save_type: SaveTypeMode::None,
        simulation_settings: SimulationPolicyDigest::from_bytes([job.policy; 32]),
    };
    let delay = option("--netplay-delay").parse().unwrap();
    let config = HandshakeConfig {
        session: NetplaySessionId::from_bytes(session),
        protocol_version: NETPLAY_PROTOCOL_VERSION,
        rom_sha256: identity.rom_sha256,
        runtime_build: *identity.fingerprint().as_bytes(),
        tv_type: identity.tv_type,
        ports: ControllerPortSet::from_bits(ownership.host.bits() | ownership.guest.bits())
            .unwrap(),
        ownership,
        input_delay: InputDelay::new(delay),
        capacity: NonZeroU16::new(option("--netplay-capacity").parse().unwrap()).unwrap(),
        simulation_policy: identity.simulation_settings,
    };
    let attempts = NonZeroU16::new(5000).unwrap();
    let (mut transport, mut source) = LoopbackUdpTransport::connect_with_retry_policy(
        UdpSocket::bind(option("--netplay-bind")).unwrap(),
        option("--netplay-peer").parse().unwrap(),
        NetplayPeer::Host,
        config,
        UdpRetryPolicy::new(attempts, attempts),
    )
    .unwrap();
    let room = RoomLinkClient::connect(option("--room-link").parse().unwrap(), &session, || {});
    let room = room.unwrap();

    let mut tracker = LockstepDigestTracker::new(config.lockstep_config());
    let mut state: [u8; 32] = Sha256::digest(job.saves.concat()).into();
    let mut idle_from = [None; 4];
    let (mut sampled, mut committed) = (0, 0);
    let mut held: Option<LockstepPollDigest> = None;
    let mut next_tick = Instant::now();
    let mut reported = false;
    loop {
        loop {
            match transport.receive() {
                Ok(UdpTransportEvent::Idle) => break,
                Ok(UdpTransportEvent::RemoteDigest(report)) => {
                    tracker.receive_remote_digest(report).expect("no desync");
                }
                Ok(_) => {}
                // The match ended; the app no longer needs this runner.
                Err(UdpTransportError::Disconnected(_)) => return,
                Err(error) => panic!("{error}"),
            }
        }
        let mut unsent = false;
        if transport.is_established() {
            while !ownership.host.is_empty() && sampled <= committed + delay {
                let poll = ControllerPollOrdinal::new(sampled);
                let pads = ownership
                    .host
                    .iter()
                    .map(|port| (port, scripted(port, sampled)));
                let bundle = InputBundle::try_new(config.session, poll, pads).unwrap();
                match transport.queue_input(bundle) {
                    Ok(()) => sampled += 1,
                    Err(UdpTransportError::SendWindowFull { .. }) => break,
                    Err(error) => panic!("{error}"),
                }
                unsent = true;
            }
            let poll = ControllerPollOrdinal::new(committed);
            let request = InputPollRequest::new(config.session, poll, config.ports);
            if held.is_none() && committed < job.polls {
                if let Ok(bundle) = source.take_for_poll(request) {
                    let mut hash = Sha256::new();
                    hash.update(state);
                    for (port, pad) in bundle.inputs() {
                        hash.update(pad.button.to_le_bytes());
                        hash.update([pad.stick_x as u8, pad.stick_y as u8]);
                        let idle = &mut idle_from[port.index()];
                        if pad == ContInput::default() {
                            idle.get_or_insert(committed);
                        } else {
                            *idle = None;
                        }
                    }
                    state = hash.finalize().into();
                    held = Some(LockstepPollDigest {
                        session: config.session,
                        ordinal: poll,
                        digest: SimulationStateDigest::from_bytes(state),
                    });
                }
            }
        }
        if let Some(report) = held {
            // Either call refuses until earlier digests arrive; retry both.
            let recorded = tracker.record_local_digest(report.ordinal, report.digest);
            if recorded.is_ok() {
                transport.queue_digest(report).unwrap();
                held = None;
                committed += 1;
                unsent = true;
                if committed % 100 == 0 {
                    write_whole(
                        &job.out.with_extension("polls"),
                        committed.to_string().as_bytes(),
                    );
                }
            }
        }
        let now = Instant::now();
        if unsent || now >= next_tick {
            transport.tick().unwrap();
            next_tick = now + Duration::from_millis(25);
        }
        let matched_polls = tracker.next_comparison_ordinal().get();
        if matched_polls == job.polls && !reported {
            reported = true;
            let played = Played {
                matched_polls,
                final_state: fn64_net::hex(&state),
                idle_from,
            };
            write_whole(&job.out, &serde_json::to_vec(&played).unwrap());
            let text = ChatText::new(&format!("{matched_polls} polls from the drawer")).unwrap();
            room.send(&RoomCommand::Chat(text)).unwrap();
        }
        if !unsent {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
}

struct FakeGames {
    polls: u64,
    policy: u8,
    out: PathBuf,
    runner: Arc<Mutex<Option<u32>>>,
    save: Vec<u8>,
}

impl GameHost for FakeGames {
    fn boot_saves(&mut self, rom_sha256: [u8; 32]) -> std::io::Result<Vec<BootSave>> {
        assert_eq!(rom_sha256, ROM);
        let save = BootSave::new(SaveKind::Cartridge, self.save.clone());
        Ok(vec![save.expect("sized like a save")])
    }

    fn launch(&mut self, spec: &RunnerSpec) -> std::io::Result<Child> {
        let job = Job {
            netplay_args: spec.netplay_args(),
            saves: spec
                .saves
                .iter()
                .map(|save| save.bytes().to_vec())
                .collect(),
            policy: self.policy,
            polls: self.polls,
            out: self.out.clone(),
        };
        // A serialized save can exceed the per-string limit at exec.
        let job_file = self.out.with_extension("job.json");
        std::fs::write(&job_file, serde_json::to_vec(&job)?)?;
        let child = Command::new(std::env::current_exe()?)
            .args(["--exact", "fake_runner", "--ignored", "--nocapture"])
            .env(RUNNER_JOB_FILE, job_file)
            .stdout(Stdio::null())
            .spawn()?;
        *self.runner.lock().unwrap() = Some(child.id());
        Ok(child)
    }
}

struct Member {
    room: RoomClient,
    out: PathBuf,
    runner: Arc<Mutex<Option<u32>>>,
}

impl Member {
    fn open(
        relay_url: &str,
        target: RoomTarget,
        polls: u64,
        policy: u8,
        id: usize,
        dir: &Path,
    ) -> Self {
        let out = dir.join(format!("member-{id}.json"));
        let runner = Arc::new(Mutex::new(None));
        let games = FakeGames {
            polls,
            policy,
            out: out.clone(),
            runner: Arc::clone(&runner),
            // Only the host's is ever used.
            save: vec![id as u8 + 1; 0x2_0000],
        };
        let config = RoomConfig {
            relay_url: relay_url.to_owned(),
            target,
            name: None,
        };
        Self {
            room: RoomClient::open(config, Box::new(games), || {}).unwrap(),
            out,
            runner,
        }
    }

    fn view(&self) -> Arc<RoomView> {
        self.room.view()
    }

    fn chat(&self, text: &str) {
        self.room
            .command(RoomCommand::Chat(ChatText::new(text).unwrap()));
    }

    /// What `author` said, as this member saw it.
    fn heard_from(&self, author: &str) -> Vec<String> {
        let view = self.view();
        view.chat
            .iter()
            .filter(|line| line.author.as_deref() == Some(author))
            .map(|line| line.text.clone())
            .collect()
    }

    fn played(&self) -> Option<Played> {
        Some(serde_json::from_slice(&std::fs::read(&self.out).ok()?).unwrap())
    }

    fn polls_so_far(&self) -> u64 {
        std::fs::read_to_string(self.out.with_extension("polls"))
            .map_or(0, |polls| polls.parse().unwrap())
    }
}

fn until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

const SOON: Duration = Duration::from_secs(30);

struct Party {
    members: Vec<Member>,
    _dir: tempfile::TempDir,
    relay: LocalRelayServer,
}

/// One member per policy through `address`'s faults, with the host's game picked.
fn party(polls: u64, policies: &[u8], profile: FaultProfile) -> (Party, FaultProxy) {
    let relay =
        LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let proxy = FaultProxy::start(relay.local_addr(), profile).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let url = proxy.ws_base_url();
    let create = RoomTarget::Create {
        private: true,
        public_listing: None,
    };
    let mut members = vec![Member::open(
        &url,
        create,
        polls,
        policies[0],
        0,
        dir.path(),
    )];
    until("the room", SOON, || members[0].view().is_open());
    for (id, &policy) in policies.iter().enumerate().skip(1) {
        let invite = Invite::parse(&members[0].view().invite).unwrap();
        let join = RoomTarget::Join(invite);
        members.push(Member::open(&url, join, polls, policy, id, dir.path()));
        until("everyone to see the newcomer", SOON, || {
            members
                .iter()
                .all(|member| member.view().members.len() == id + 1)
        });
    }
    members[0].room.command(RoomCommand::SelectGame(GameRef {
        rom_sha256: Hex(ROM),
        title: GameTitle::new("Hash chain").unwrap(),
        game_code: Hex([0; 4]),
    }));
    until("the game", SOON, || {
        members.iter().all(|member| member.view().game.is_some())
    });
    let party = Party {
        members,
        _dir: dir,
        relay,
    };
    (party, proxy)
}

impl Party {
    fn start(&self) {
        for member in &self.members {
            member.room.set_rom_status(ROM, RomStatus::HasGame);
        }
        let host = &self.members[0].room;
        until("everyone to have the game", SOON, || {
            let view = host.view();
            view.start_block.is_none()
                && view.members[1..]
                    .iter()
                    .all(|member| member.ping_ms.is_some())
        });
        host.command(RoomCommand::StartMatch);
        until("everyone to play", SOON, || {
            self.members
                .iter()
                .all(|member| member.view().phase == MatchPhase::Playing)
        });
    }

    /// Each member sends three lines; everyone else must read them in order.
    fn everyone_chats(&self, topic: &str) {
        let lines: Vec<String> = (0..3).map(|line| format!("{topic} {line}")).collect();
        for line in &lines {
            for member in &self.members {
                member.chat(line);
            }
        }
        for author in 1..=4 {
            let author = format!("Player {author}");
            for member in &self.members {
                until("chat", SOON, || {
                    let heard = member.heard_from(&author);
                    let on_topic: Vec<_> = heard
                        .into_iter()
                        .filter(|line| line.starts_with(topic))
                        .collect();
                    assert!(lines.starts_with(&on_topic), "out of order: {on_topic:?}");
                    on_topic.len() == lines.len()
                });
            }
        }
    }

    fn results(&self, members: &[usize], limit: Duration) -> Vec<Played> {
        until("the match to finish", limit, || {
            members
                .iter()
                .all(|&id| self.members[id].played().is_some())
        });
        members
            .iter()
            .map(|&id| self.members[id].played().unwrap())
            .collect()
    }
}

/// Between any two members: 80 ms one way, up to 20 ms jitter, 2% loss. Each
/// message crosses the proxy twice, so each crossing gets half.
const INTERNET: FaultProfile = FaultProfile {
    base_delay_ms: 40,
    jitter_ms: 10,
    loss_per_mille: 10,
    drop_connection_after_chunks: None,
    seed: 0x5EED_0004,
};

#[test]
fn four_members_play_3600_polls_in_lockstep_over_a_lossy_internet() {
    const POLLS: u64 = 3600;
    let (party, proxy) = party(POLLS, &[1; 4], INTERNET);
    party.start();
    party.everyone_chats("during the match");
    // The host can have a ping for every member before this player receives a pong.
    until("the fourth player's first ping", SOON, || {
        let link = party.members[3].view().link.expect("a player has a link");
        if link.ping_ms == 0 {
            return false;
        }
        assert!(link.ping_ms >= 160, "{link:?}");
        true
    });
    let played = party.results(&[0, 1, 2, 3], Duration::from_secs(240));
    for result in &played {
        assert_eq!(result.matched_polls, POLLS);
        assert_eq!(result.idle_from, [None; 4]);
        assert_eq!(result.final_state, played[0].final_state);
    }
    assert!(proxy.lost_chunks() > 0, "the proxy injected no loss");
    // The drawer's chat crosses the room link and the relay.
    until("chat from every drawer", SOON, || {
        (1..=4).all(|author| {
            let line = format!("{POLLS} polls from the drawer");
            party.members[0]
                .heard_from(&format!("Player {author}"))
                .contains(&line)
        })
    });
    party.members[0].room.command(RoomCommand::EndMatch);
    until("the lobby", SOON, || {
        party
            .members
            .iter()
            .all(|member| member.view().phase == MatchPhase::Lobby)
    });
    assert!(
        party
            .members
            .iter()
            .all(|member| member.view().outcome.is_none())
    );
}

fn kill(pid: u32) {
    let mut command = if cfg!(windows) {
        let mut command = Command::new("taskkill");
        command.args(["/F", "/PID"]);
        command
    } else {
        let mut command = Command::new("kill");
        command.arg("-9");
        command
    };
    assert!(command.arg(pid.to_string()).status().unwrap().success());
}

fn survives_losing_the_runner_of(victim: usize) {
    const POLLS: u64 = 1500;
    let quick = FaultProfile {
        base_delay_ms: 4,
        jitter_ms: 3,
        ..FaultProfile::default()
    };
    let (party, _proxy) = party(POLLS, &[1; 4], quick);
    party.start();
    until("the match to be under way", SOON, || {
        party.members[victim].polls_so_far() >= 300
    });
    kill(party.members[victim].runner.lock().unwrap().unwrap());

    let survivors: Vec<usize> = (0..4).filter(|&id| id != victim).collect();
    let played = party.results(&survivors, Duration::from_secs(60));
    let dropped_at = played[0].idle_from[victim].expect("the lost seat goes idle");
    assert!((300..POLLS).contains(&dropped_at), "{dropped_at}");
    for result in &played {
        assert_eq!(result.matched_polls, POLLS);
        assert_eq!(result, &played[0]);
        assert_eq!(result.idle_from.iter().flatten().count(), 1);
    }
    party.everyone_chats("after the crash");
    for (id, member) in party.members.iter().enumerate() {
        let view = member.view();
        assert!(view.is_open());
        assert_eq!(view.members.len(), 4);
        let expected = if id == victim {
            MatchPhase::OthersPlaying
        } else {
            MatchPhase::Playing
        };
        assert_eq!(view.phase, expected);
        assert!(matches!(
            &view.outcome,
            Some(MatchOutcome::RunnerGone { mine, .. }) if *mine == (id == victim)
        ));
    }
}

#[test]
fn killing_a_guests_runner_costs_only_its_seat() {
    survives_losing_the_runner_of(2);
}

#[test]
fn killing_the_hosts_runner_costs_only_its_seat() {
    survives_losing_the_runner_of(0);
}

/// Join straight at the relay, ahead of the news of it, which reaches the
/// playing members through the slow proxy. Returns the connection and every
/// raw payload that arrived within `watch`.
fn eavesdrop(party: &Party, watch: Duration) -> (WsRelayTransport, Vec<Vec<u8>>) {
    let invite = Invite::parse(&party.members[0].view().invite).unwrap();
    let mut joined = None;
    until("a free place", SOON, || {
        let entry = RoomEntry::Join {
            code: &invite.code,
            join_key: invite.join_key.as_deref(),
        };
        joined = WsRelayTransport::connect(&party.relay.ws_base_url(), entry).ok();
        joined.is_some()
    });
    let mut newcomer = joined.unwrap();
    let mut payloads = Vec::new();
    let deadline = Instant::now() + watch;
    while Instant::now() < deadline {
        match newcomer.try_event().unwrap() {
            Some(RelayEvent::Data { payload, .. }) => payloads.push(payload),
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    (newcomer, payloads)
}

fn assert_encrypted_control_only(payloads: &[Vec<u8>]) {
    for payload in payloads {
        // Every frame crossing the relay is AEAD-encrypted (`FN6E\x01`), never plaintext `FN6R\x01`.
        assert!(
            payload.starts_with(&ENVELOPE_MAGIC),
            "unexpected non-AEAD payload: {:?}",
            &payload[..payload.len().min(12)]
        );
        assert!(
            RoomMessage::decode(payload).is_err(),
            "plaintext RoomMessage leaked across relay"
        );
        // Broadcast control frames (including SeatDrop held-input history) stay
        // within the bounded control ceiling + AEAD overhead; no 32 KiB+ saves leak.
        assert!(
            payload.len() <= MAX_CONTROL_BYTES + 64,
            "unexpected bulk payload of {} bytes reached eavesdropper",
            payload.len()
        );
    }
}

#[test]
fn nobody_who_joins_mid_match_receives_match_data() {
    let slow = FaultProfile {
        base_delay_ms: 100,
        ..FaultProfile::default()
    };
    let (party, _proxy) = party(3600, &[1; 3], slow);
    party.start();
    until("play to begin", SOON, || {
        party.members[0].polls_so_far() > 60
    });
    let (_fourth, payloads) = eavesdrop(&party, Duration::from_secs(1));
    assert_encrypted_control_only(&payloads);

    // A player leaves the full room; the others are still sending to it when
    // the next newcomer takes its place.
    let Party {
        mut members,
        relay,
        _dir,
    } = party;
    let left = members.pop().unwrap();
    assert_eq!(left.view().me.0, 2);
    let party = Party {
        members,
        relay,
        _dir,
    };
    let leaving = std::thread::spawn(move || drop(left));
    let (fifth, payloads) = eavesdrop(&party, Duration::from_secs(1));
    assert_encrypted_control_only(&payloads);
    assert_eq!(fifth.local_peer_id(), 4);
    leaving.join().unwrap();
    let before = party.members[0].polls_so_far();
    until("the others to play on", SOON, || {
        party.members[0].polls_so_far() > before + 60
    });
}

#[test]
fn a_policy_mismatch_stops_every_runner_before_its_first_poll() {
    let (party, _proxy) = party(100, &[1, 1, 9, 1], FaultProfile::default());
    for member in &party.members {
        member.room.set_rom_status(ROM, RomStatus::HasGame);
    }
    let host = &party.members[0].room;
    until("everyone to have the game", SOON, || {
        host.view().start_block.is_none()
    });
    host.command(RoomCommand::StartMatch);
    until("the refusal", SOON, || {
        party
            .members
            .iter()
            .all(|member| member.view().outcome.is_some())
    });
    for member in &party.members {
        let view = member.view();
        let Some(MatchOutcome::Refused(block)) = &view.outcome else {
            panic!("{:?}", view.outcome);
        };
        let StartBlock::Mismatch {
            member: id, field, ..
        } = block
        else {
            panic!("{block:?}");
        };
        assert_eq!((id.0, *field), (2, IdentityField::SimulationSettings));
        assert_eq!(view.phase, MatchPhase::Lobby);
        assert_eq!(member.polls_so_far(), 0);
        assert!(member.played().is_none());
    }
    party.everyone_chats("still here");
}
