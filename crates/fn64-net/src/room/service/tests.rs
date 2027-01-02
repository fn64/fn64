use super::super::StateReport;
use super::super::message::{GameTitle, MatchFrame, SaveKind, pad_bytes};
use super::*;
use crate::IdentityField;
use crate::admission::tests::{identity, offer};
use crate::fingerprint::SemanticIdentity;
use fn64_runtime::multiplayer::wire::{PortOwnership, SimulationPolicyDigest};
use fn64_runtime::{
    ContInput, ControllerPollOrdinal, InputBundle, InputDelay, NetplaySessionId,
    SimulationStateDigest,
};
use std::num::NonZeroU16;

mod rollback;

const MATCH: MatchId = Hex([9; 16]);

fn game() -> GameRef {
    GameRef {
        rom_sha256: Hex(identity().rom_sha256),
        title: GameTitle::new("Test cartridge").unwrap(),
        game_code: Hex(*b"\0\0\0\0"),
    }
}

/// Services joined by a relay that keeps each sender's order, like the real
/// one, and delivers everything through the message codec.
struct Room {
    now: Instant,
    services: BTreeMap<u8, RoomService>,
    queue: VecDeque<(u8, u8, Vec<u8>)>,
    outputs: BTreeMap<u8, Vec<Output>>,
    held_hello: BTreeMap<u8, Vec<Output>>,
    /// Data and save messages each member was sent.
    bulk_received: BTreeMap<u8, usize>,
    /// Everything the relay carried, while present.
    log: Option<Vec<Vec<u8>>>,
    /// A member whose app predates rollback and drops what it cannot decode.
    older: Option<u8>,
    dropped_by_older: usize,
}

impl Room {
    fn new(members: u8) -> Self {
        let mut room = Self {
            now: Instant::now(),
            services: BTreeMap::new(),
            queue: VecDeque::new(),
            outputs: BTreeMap::new(),
            held_hello: BTreeMap::new(),
            bulk_received: BTreeMap::new(),
            log: None,
            older: None,
            dropped_by_older: 0,
        };
        for id in 0..members {
            room.join(id);
        }
        room
    }

    fn join(&mut self, id: u8) {
        self.connect(id);
        self.notice(id);
        self.settle();
    }

    /// The relay has let `id` in, but nobody has processed that yet.
    fn connect(&mut self, id: u8) {
        let mut service =
            RoomService::new(MemberId(id), None, "ABC234".into(), String::new(), self.now);
        for &other in self.services.keys() {
            service.peer_joined(MemberId(other), self.now);
        }
        self.held_hello.insert(id, service.take_outputs());
        self.services.insert(id, service);
    }

    /// The news arrives, and the newcomer's own first message after it.
    fn notice(&mut self, newcomer: u8) {
        for (_, service) in self.services.iter_mut().filter(|(id, _)| **id != newcomer) {
            service.peer_joined(MemberId(newcomer), self.now);
        }
        let hello = self.held_hello.remove(&newcomer).unwrap_or_default();
        self.at(newcomer).out.extend(hello);
    }

    fn leave(&mut self, id: u8) {
        self.collect();
        self.services.remove(&id);
        self.queue.retain(|(_, to, _)| *to != id);
        self.settle();
        for service in self.services.values_mut() {
            service.peer_left(MemberId(id), self.now);
        }
        self.settle();
    }

    fn at(&mut self, id: u8) -> &mut RoomService {
        self.services.get_mut(&id).unwrap()
    }

    /// Move what services want sent into the relay's queue.
    fn collect(&mut self) {
        let ids: Vec<u8> = self.services.keys().copied().collect();
        for &from in &ids {
            for output in self.at(from).take_outputs() {
                let (to, message) = match output {
                    Output::Send { to, message } => (Some(to), message),
                    Output::Announce(message) => (None, RoomMessage::Control(message)),
                    output => {
                        self.outputs.entry(from).or_default().push(output);
                        continue;
                    }
                };
                let bytes = message.encode();
                let targets = ids
                    .iter()
                    .filter(|&&id| id != from && to.is_none_or(|to| to.0 == id));
                self.queue
                    .extend(targets.map(|&target| (from, target, bytes.clone())));
            }
        }
    }

    fn deliver(&mut self, (from, to, bytes): (u8, u8, Vec<u8>)) {
        if let Some(log) = &mut self.log {
            log.push(bytes.clone());
        }
        if self.older == Some(to) && bytes.windows(8).any(|word| word == b"rollback") {
            self.dropped_by_older += 1;
            return;
        }
        let message = RoomMessage::decode(&bytes).unwrap();
        if !matches!(message, RoomMessage::Control(_)) {
            *self.bulk_received.entry(to).or_default() += 1;
        }
        let now = self.now;
        self.at(to).receive(MemberId(from), message, now);
    }

    fn settle(&mut self) {
        self.collect();
        while let Some(message) = self.queue.pop_front() {
            self.deliver(message);
            self.collect();
        }
    }

    fn command(&mut self, id: u8, command: RoomCommand) {
        let now = self.now;
        self.at(id).command(command, now);
        self.settle();
    }

    fn taken(&mut self, id: u8) -> Vec<Output> {
        self.outputs.remove(&id).unwrap_or_default()
    }

    fn pick_game(&mut self, statuses: &[RomStatus]) {
        self.command(0, RoomCommand::SelectGame(game()));
        for (id, &status) in (0..).zip(statuses) {
            self.at(id).set_rom_status(game().rom_sha256, status);
        }
        self.settle();
    }

    fn propose(&mut self, saves: Vec<BootSave>) {
        self.command(0, RoomCommand::StartMatch);
        assert_eq!(self.taken(0), [Output::ReadSaves]);
        let now = self.now;
        self.at(0).propose_match(MATCH, saves, now);
        self.settle();
    }

    fn ready(&mut self, id: u8, identity: SemanticIdentity) {
        let now = self.now;
        let config = runner_offer(id, identity);
        self.at(id).runner_ready(config, now);
        self.settle();
    }

    fn play(&mut self, members: u8) {
        self.pick_game(&vec![RomStatus::HasGame; members.into()]);
        self.propose(vec![]);
        for id in 0..members {
            self.ready(id, identity());
        }
        for id in 0..members {
            assert!(self.taken(id).contains(&Output::StartRunner), "member {id}");
        }
    }
}

/// What the runner in seat `id + 1` of four would offer.
fn runner_offer(id: u8, identity: SemanticIdentity) -> HandshakeConfig {
    let ports = fn64_runtime::ControllerPortSet::from_bits(0b1111).unwrap();
    let own = fn64_runtime::ControllerPortSet::from_bits(1 << id).unwrap();
    let rest = fn64_runtime::ControllerPortSet::from_bits(0b1111 ^ (1 << id)).unwrap();
    HandshakeConfig {
        session: NetplaySessionId::from_bytes(MATCH.0),
        ports,
        ownership: PortOwnership {
            host: own,
            guest: rest,
        },
        input_delay: InputDelay::new(2),
        capacity: NonZeroU16::new(12).unwrap(),
        ..offer(identity)
    }
}

fn sample(id: u8, poll: u64, button: u16) -> InputBundle {
    let pad = ContInput {
        button,
        ..ContInput::default()
    };
    let port = Seat::ALL[usize::from(id)].port();
    let session = NetplaySessionId::from_bytes(MATCH.0);
    InputBundle::try_new(session, ControllerPollOrdinal::new(poll), [(port, pad)]).unwrap()
}

#[test]
fn newcomers_take_free_seats_and_the_host_can_rearrange_them() {
    let mut room = Room::new(4);
    let seats = |room: &mut Room, id: u8| -> Vec<Option<u8>> {
        let view = room.at(id).view();
        view.members
            .iter()
            .map(|member| member.seat.map(u8::from))
            .collect()
    };
    assert_eq!(seats(&mut room, 3), [Some(1), Some(2), Some(3), Some(4)]);
    // Taken; ignored.
    room.command(1, RoomCommand::RequestSeat(Seat::from_number(1)));
    assert_eq!(seats(&mut room, 0), [Some(1), Some(2), Some(3), Some(4)]);
    room.command(1, RoomCommand::RequestSeat(None));
    room.command(3, RoomCommand::RequestSeat(Seat::from_number(2)));
    assert_eq!(seats(&mut room, 2), [Some(1), None, Some(3), Some(2)]);
    let swap = |member, seat| RoomCommand::AssignSeat {
        member: MemberId(member),
        seat: Seat::from_number(seat),
    };
    room.command(0, swap(0, 3));
    assert_eq!(seats(&mut room, 1), [Some(3), None, Some(1), Some(2)]);
    // A guest has no such authority.
    room.command(2, swap(2, 3));
    assert_eq!(seats(&mut room, 1), [Some(3), None, Some(1), Some(2)]);
}

#[test]
fn a_guest_cannot_speak_for_the_host() {
    let mut room = Room::new(3);
    let before = room.at(2).roster().clone();
    let forged = [
        ControlMessage::Roster {
            roster: Roster::default(),
        },
        ControlMessage::MatchPropose {
            binding: Hex([0; 32]),
            plan: MatchPlan {
                id: MATCH,
                rom_sha256: game().rom_sha256,
                players: vec![MatchPlayer {
                    id: MemberId(2),
                    seat: Seat::from_number(1),
                }],
                delay: 2,
                saves: vec![],
                cold_aot: None,
            },
            max_speculative_fields: 0,
        },
        ControlMessage::WrongVersion { protocol: 9 },
    ];
    let now = room.now;
    for message in forged {
        for to in [0, 2] {
            room.at(to)
                .receive(MemberId(1), RoomMessage::Control(message.clone()), now);
        }
    }
    room.settle();
    assert_eq!(*room.at(2).roster(), before);
    assert_eq!(room.at(2).view().phase, MatchPhase::Lobby);
    assert!(room.at(2).view().is_open());
}

#[test]
fn ping_replies_require_membership_and_have_independent_sliding_limits() {
    let mut room = Room::new(3);
    let now = room.now;
    let host = room.at(0);
    host.peer_joined(MemberId(3), now);
    let mut ping = |from, sent_ms| {
        host.receive(
            from,
            RoomMessage::Control(ControlMessage::Ping { sent_ms }),
            now + Duration::from_millis(sent_ms),
        );
        let outputs = host.take_outputs();
        if outputs.is_empty() {
            return false;
        }
        assert_eq!(
            outputs,
            [Output::Send {
                to: from,
                message: RoomMessage::Control(ControlMessage::Pong { sent_ms }),
            }]
        );
        true
    };
    let mut replies = [0; 3];
    for ms in (0..1000).step_by(4) {
        replies[0] += usize::from(ping(MemberId(3), ms));
        replies[1] += usize::from(ping(MemberId(1), ms));
        if ms % 200 == 0 && ms < 600 {
            replies[2] += usize::from(ping(MemberId(2), ms));
        }
    }
    assert_eq!(replies, [0, 4, 3]);
    assert!(ping(MemberId(1), 1000));
    assert!(!ping(MemberId(1), 1001));
    assert!(!host.is_closed());
}

#[test]
fn encrypted_chat_before_hello_cannot_reach_the_room() {
    use crate::room::{CryptoEvent, RoomCipher};

    let mut room = Room::new(1);
    let now = room.now;
    let from = MemberId(1);
    let host = room.at(0);
    host.peer_joined(from, now);
    let mut receiver = RoomCipher::new_host(host.code.clone(), None, None).unwrap();
    let (mut sender, hello) = RoomCipher::new_guest(from, host.code.clone(), None, None).unwrap();
    let CryptoEvent::SendHandshakes(grants) = receiver.receive(from, &hello, now).unwrap() else {
        panic!("expected grant");
    };
    assert_eq!(
        sender.receive(MemberId::HOST, &grants[0].1, now).unwrap(),
        CryptoEvent::KeyEstablished
    );
    let chat = RoomMessage::Control(ControlMessage::Chat {
        text: ChatText::new("test").unwrap(),
    });
    let sealed = sender.seal(&chat.encode(), now).unwrap();
    let CryptoEvent::Plaintext(bytes) = receiver.receive(from, &sealed, now).unwrap() else {
        panic!("expected chat");
    };
    host.receive(from, RoomMessage::decode(&bytes).unwrap(), now);
    assert!(host.view().chat.is_empty());
    assert!(host.take_outputs().is_empty());
}

#[test]
fn hello_deadline_is_host_only_and_cannot_be_extended_by_activity() {
    let mut room = Room::new(2);
    let now = room.now;
    let deadline = now + Duration::from_secs(10);
    for id in [0, 1] {
        let service = room.at(id);
        for peer in [MemberId(2), MemberId(3)] {
            service.peer_joined(peer, now);
        }
        let kicks = |service: &mut RoomService, at| {
            service.tick(at);
            service
                .take_outputs()
                .into_iter()
                .filter_map(|output| match output {
                    Output::KickPeer { member } => Some(member),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let before = deadline - Duration::from_millis(1);
        service.receive(
            MemberId(2),
            RoomMessage::Control(ControlMessage::Ping { sent_ms: 1 }),
            before,
        );
        assert!(kicks(service, before).is_empty());
        let expected = if id == 0 {
            vec![MemberId(2), MemberId(3)]
        } else {
            vec![]
        };
        assert_eq!(kicks(service, deadline), expected);
        assert!(kicks(service, deadline + Duration::from_secs(1)).is_empty());
        assert_eq!(service.roster().members.len(), 2);
    }
}

#[test]
fn chat_reaches_everyone_in_order_under_the_senders_own_name() {
    let mut room = Room::new(3);
    room.command(1, RoomCommand::SetName(MemberName::new("Robin").unwrap()));
    for text in ["one", "two"] {
        room.command(1, RoomCommand::Chat(ChatText::new(text).unwrap()));
    }
    for id in 0..3 {
        let chat = room.at(id).view().chat;
        let said: Vec<_> = chat
            .iter()
            .filter(|line| line.author.as_deref() == Some("Robin"))
            .map(|line| line.text.as_str())
            .collect();
        assert_eq!(said, ["one", "two"], "member {id}");
    }
}

#[test]
fn a_seated_member_without_the_game_is_named_and_a_watching_one_is_left_out() {
    let mut room = Room::new(3);
    assert_eq!(room.at(0).start_block(), Some(StartBlock::NoGame));
    room.pick_game(&[RomStatus::HasGame, RomStatus::HasGame]);
    let member = MemberId(2);
    let block = |room: &mut Room| room.at(0).start_block();
    assert_eq!(block(&mut room), Some(StartBlock::CheckingGame { member }));
    for (status, expected) in [
        (
            RomStatus::DifferentVersion,
            StartBlock::DifferentVersion { member },
        ),
        (RomStatus::MissingGame, StartBlock::MissingGame { member }),
    ] {
        room.at(2).set_rom_status(game().rom_sha256, status);
        room.settle();
        assert_eq!(block(&mut room), Some(expected));
        room.command(0, RoomCommand::StartMatch);
        assert_eq!(room.taken(0), []);
    }
    let view = room.at(0).view();
    assert_eq!(
        view.explain(&StartBlock::MissingGame { member }),
        "Player 3 does not have this game."
    );

    room.command(2, RoomCommand::RequestSeat(None));
    assert_eq!(block(&mut room), None);
    let save = BootSave::new(SaveKind::Cartridge, vec![7; 512]).unwrap();
    room.propose(vec![save]);
    for id in 0..2 {
        room.ready(id, identity());
        assert!(matches!(room.taken(id)[0], Output::LaunchRunner { .. }));
    }
    for id in 0..2 {
        room.at(id)
            .lockstep()
            .unwrap()
            .local_input(sample(id, 0, 1));
        room.at(id).flush_match_frame();
    }
    room.settle();
    // One save and one frame; the member without the game got neither.
    assert_eq!(room.bulk_received, BTreeMap::from([(0, 1), (1, 2)]));
    assert_eq!(room.taken(2), []);
    assert_eq!(room.at(2).view().phase, MatchPhase::OthersPlaying);
}

#[test]
fn a_late_joiner_gets_no_match_data_even_before_anyone_notices_it() {
    let mut room = Room::new(2);
    room.pick_game(&[RomStatus::HasGame; 2]);
    // One newcomer beats the saves, the other the match frames.
    room.connect(2);
    room.propose(vec![
        BootSave::new(SaveKind::Cartridge, vec![7; 512]).unwrap(),
    ]);
    for id in 0..2 {
        room.ready(id, identity());
    }
    room.connect(3);
    let exchange = |room: &mut Room, poll| {
        for id in 0..2 {
            let lockstep = room.at(id).lockstep().unwrap();
            lockstep.local_input(sample(id, poll, 1));
            room.at(id).flush_match_frame();
        }
        room.settle();
    };
    exchange(&mut room, 0);
    assert_eq!(room.bulk_received, BTreeMap::from([(0, 1), (1, 2)]));
    room.notice(2);
    room.notice(3);
    exchange(&mut room, 1);
    assert_eq!(room.bulk_received, BTreeMap::from([(0, 2), (1, 3)]));
}

#[test]
fn a_mismatched_policy_blocks_the_start_and_names_the_member_and_field() {
    let mut room = Room::new(4);
    room.pick_game(&[RomStatus::HasGame; 4]);
    room.propose(vec![]);
    let altered = SemanticIdentity {
        simulation_settings: SimulationPolicyDigest::from_bytes([0xEE; 32]),
        ..identity()
    };
    for (id, identity) in [
        (1, identity()),
        (2, altered),
        (3, identity()),
        (0, identity()),
    ] {
        room.ready(id, identity);
    }
    for id in 0..4 {
        let outputs = room.taken(id);
        assert!(!outputs.contains(&Output::StartRunner));
        assert_eq!(outputs.last(), Some(&Output::StopRunner));
        let view = room.at(id).view();
        assert_eq!(view.phase, MatchPhase::Lobby);
        let Some(MatchOutcome::Refused(block)) = &view.outcome else {
            panic!("member {id}: {:?}", view.outcome);
        };
        assert!(matches!(
            block,
            StartBlock::Mismatch {
                member: MemberId(2),
                field: IdentityField::SimulationSettings,
                ..
            }
        ));
        assert_eq!(
            view.explain(block),
            "Player 3's simulation settings digest does not match the host's."
        );
    }
}

#[test]
fn saves_must_all_arrive_and_match_their_digest_before_a_runner_boots() {
    let mut room = Room::new(2);
    room.pick_game(&[RomStatus::HasGame; 2]);
    let cartridge = BootSave::new(SaveKind::Cartridge, vec![7; 512]).unwrap();
    let pak = BootSave::new(SaveKind::ControllerPak, vec![8; 0x8000]).unwrap();
    room.command(0, RoomCommand::StartMatch);
    let now = room.now;
    room.at(0)
        .propose_match(MATCH, vec![cartridge.clone(), pak.clone()], now);
    room.collect();
    let is_save =
        |bytes: &[u8]| matches!(RoomMessage::decode(bytes), Ok(RoomMessage::BootSave { .. }));
    let mut withheld = Vec::new();
    while let Some(message) = room.queue.pop_front() {
        if is_save(&message.2) {
            withheld.push(message);
        } else {
            room.deliver(message);
        }
        room.collect();
    }
    let corrupt = BootSave::new(SaveKind::Cartridge, vec![6; 512]).unwrap();
    let message = RoomMessage::BootSave {
        id: MATCH,
        save: corrupt,
    };
    room.at(1).receive(MemberId(0), message, now);
    room.deliver(withheld.remove(0));
    room.settle();
    assert_eq!(room.taken(1), []);
    room.deliver(withheld.remove(0));
    room.settle();
    let launched = room.taken(1);
    let [Output::LaunchRunner { saves, .. }] = &launched[..] else {
        panic!("{launched:?}");
    };
    assert_eq!(*saves, [cartridge, pak]);
}

#[test]
fn a_crashed_runner_loses_its_seat_and_nothing_else() {
    for crashed in 0..4 {
        let mut room = Room::new(4);
        room.play(4);
        for poll in 0..3 {
            for id in 0..4 {
                room.at(id)
                    .lockstep()
                    .unwrap()
                    .local_input(sample(id, poll, 0x10 + u16::from(id)));
                room.at(id).flush_match_frame();
            }
        }
        room.settle();
        let now = room.now;
        room.at(crashed).runner_exited(RunnerExit::Crashed, now);
        room.settle();
        for id in 0..4 {
            let view = room.at(id).view();
            assert_eq!(view.members.len(), 4);
            let Some(MatchOutcome::RunnerGone { mine, reason, .. }) = view.outcome else {
                panic!("member {id}: {:?}", view.outcome);
            };
            assert_eq!((mine, reason), (id == crashed, GoneReason::Crashed));
            if id == crashed {
                assert_eq!(view.phase, MatchPhase::OthersPlaying);
                continue;
            }
            assert_eq!(view.phase, MatchPhase::Playing);
            let lockstep = room.at(id).lockstep().unwrap();
            for poll in 0..3 {
                assert!(lockstep.remote_input().is_some(), "member {id} poll {poll}");
                lockstep.remote_input_sent();
            }
            assert_eq!(lockstep.remote_input(), None);
        }
        // The next poll needs only the survivors.
        for id in (0..4).filter(|&id| id != crashed) {
            room.at(id)
                .lockstep()
                .unwrap()
                .local_input(sample(id, 3, 5));
            room.at(id).flush_match_frame();
        }
        room.settle();
        for id in (0..4).filter(|&id| id != crashed) {
            let bundle = room.at(id).lockstep().unwrap().remote_input().unwrap();
            let port = Seat::ALL[usize::from(crashed)].port();
            assert_eq!(bundle.input(port), Some(ContInput::default()));
        }
        room.command(
            crashed,
            RoomCommand::Chat(ChatText::new("still here").unwrap()),
        );
        assert_eq!(
            room.at((crashed + 1) % 4).view().chat.last().unwrap().text,
            "still here"
        );
    }
}

/// The dropped member's last frame reached one survivor only, and a second
/// member leaves while the first drop is still being settled.
#[test]
fn survivors_agree_on_dropped_input_that_only_one_of_them_received() {
    let mut room = Room::new(4);
    room.play(4);
    let frame = |id: u8, poll, button| RoomMessage::Frame {
        id: MATCH,
        frame: MatchFrame {
            inputs: vec![(
                poll,
                sample(id, poll, button).inputs().map(|(_, p)| p).collect(),
            )],
            digests: vec![],
        },
    };
    let now = room.now;
    for poll in 0..2 {
        room.at(1).receive(MemberId(3), frame(3, poll, 0x99), now);
    }
    room.at(0).receive(MemberId(3), frame(3, 0, 0x99), now);
    room.at(3).runner_exited(RunnerExit::Crashed, now);
    room.collect();
    // The host freezes member 3; its request is still queued when 2 leaves.
    while let Some(message) = room.queue.pop_front() {
        let done = message.1 == 0;
        room.deliver(message);
        if done {
            break;
        }
    }
    room.leave(2);
    for poll in 0..3 {
        for id in [0, 1] {
            room.at(id)
                .lockstep()
                .unwrap()
                .local_input(sample(id, poll, 1));
            room.at(id).flush_match_frame();
        }
    }
    room.settle();
    let seen = [0, 1].map(|id| -> Vec<u16> {
        (0..3)
            .map(|_| {
                let lockstep = room.at(id).lockstep().unwrap();
                let bundle = lockstep.remote_input().expect("both drops settled");
                lockstep.remote_input_sent();
                bundle.input(Seat::ALL[3].port()).unwrap().button
            })
            .collect()
    });
    assert_eq!(seen, [[0x99, 0x99, 0], [0x99, 0x99, 0]]);
}

#[test]
fn a_member_that_goes_silent_mid_match_is_dropped_by_the_host() {
    let mut room = Room::new(3);
    room.play(3);
    for _ in 0..9 {
        room.now += Duration::from_secs(1);
        let now = room.now;
        for id in [0, 1] {
            room.at(id).tick(now);
        }
        room.collect();
        // Member 2's machine is asleep.
        while let Some(message) = room.queue.pop_front() {
            if message.1 != 2 {
                room.deliver(message);
            }
            room.collect();
        }
    }
    let view = room.at(1).view();
    assert_eq!(view.phase, MatchPhase::Playing);
    let playing: Vec<_> = view.members.iter().map(|member| member.playing).collect();
    assert_eq!(playing, [true, true, false]);
}

#[test]
fn a_desync_ends_the_match_for_everyone_and_keeps_the_room() {
    let mut room = Room::new(3);
    room.play(3);
    for (id, fill) in [(0, 1), (1, 1), (2, 2)] {
        let digest = SimulationStateDigest::from_bytes([fill; 32]);
        room.at(id).lockstep().unwrap().local_digest(0, digest);
        room.at(id).flush_match_frame();
    }
    room.settle();
    let report = room.at(1).lockstep().unwrap().state_report();
    let Some((0, StateReport::Diverged { odd, .. })) = report else {
        panic!("{report:?}");
    };
    room.at(1).diverged(0, odd);
    room.settle();
    for id in 0..3 {
        assert_eq!(room.taken(id).last(), Some(&Output::StopRunner));
        let view = room.at(id).view();
        assert_eq!((view.phase, view.members.len()), (MatchPhase::Lobby, 3));
        assert_eq!(
            view.outcome,
            Some(MatchOutcome::Desync {
                poll: 0,
                odd: Some("Player 3".into()),
            })
        );
    }
    assert_eq!(room.at(0).start_block(), None);
}

#[test]
fn the_room_closes_when_its_host_leaves_and_turns_away_other_versions() {
    let mut room = Room::new(2);
    let now = room.now;
    let hello = ControlMessage::Hello {
        protocol: ROOM_PROTOCOL_VERSION + 1,
        name: MemberName::new("Old").unwrap(),
    };
    room.at(0).peer_joined(MemberId(2), now);
    room.at(0)
        .receive(MemberId(2), RoomMessage::Control(hello), now);
    assert_eq!(room.at(0).roster().members.len(), 2);
    let outputs = room.at(0).take_outputs();
    assert!(matches!(
        &outputs[..],
        [Output::Send {
            to: MemberId(2),
            message: RoomMessage::Control(ControlMessage::WrongVersion { .. }),
        }]
    ));

    room.leave(0);
    let view = room.at(1).view();
    assert_eq!(
        view.status,
        RoomStatus::Closed("The host left the room.".into())
    );
}

#[test]
fn the_delay_covers_the_slowest_pair_of_members() {
    assert_eq!(delay_for(0), 2);
    assert_eq!(delay_for(40), 3);
    assert_eq!(delay_for(180), 7);
    assert_eq!(delay_for(5_000), MatchPlan::MAX_DELAY);
    let mut room = Room::new(3);
    room.pick_game(&[RomStatus::HasGame; 3]);
    // The host is close to both guests; they are far from each other.
    let now = room.now;
    let report = ControlMessage::LinkReport { worst_ping_ms: 180 };
    room.at(0)
        .receive(MemberId(2), RoomMessage::Control(report), now);
    room.propose(vec![]);
    let launched = room.taken(1);
    let [Output::LaunchRunner { plan, .. }] = &launched[..] else {
        panic!("{launched:?}");
    };
    assert_eq!(plan.delay, 7);
    assert_eq!(pad_bytes(ContInput::default()), [0; 4]);
}

#[test]
fn single_outlier_ping_spike_does_not_inflate_initial_delay() {
    // 1. Direct host-to-guest link: steady 16 ms RTT with a single transient
    //    outlier spike (60 ms, which alone yields delay=3, or 465 ms -> delay=16)
    //    must keep median 16 ms and delay=2.
    let mut room = Room::new(3);
    room.pick_game(&[RomStatus::HasGame; 3]);
    let record_pong = |room: &mut Room, receiver: u8, peer: MemberId, rtt_ms: u64| {
        let before = room.now;
        let sent_ms = room.at(receiver).clock_ms(before);
        room.now += Duration::from_millis(rtt_ms);
        let now = room.now;
        room.at(receiver)
            .receive(peer, RoomMessage::Control(ControlMessage::Pong { sent_ms }), now);
    };

    // Host measures Member 1 with a 1-packet 60 ms spike and two 16 ms samples.
    record_pong(&mut room, 0, MemberId(1), 60);
    assert_eq!(
        room.at(0).view().members[1].ping_ms,
        None,
        "lobby view waits for warmup median before reporting settled ping"
    );
    record_pong(&mut room, 0, MemberId(1), 16);
    record_pong(&mut room, 0, MemberId(1), 16);
    assert_eq!(room.at(0).view().members[1].ping_ms, Some(16));

    // Host measures Member 2 with a 465 ms cold-connection spike first, then 16 ms, 16 ms.
    record_pong(&mut room, 0, MemberId(2), 465);
    record_pong(&mut room, 0, MemberId(2), 16);
    record_pong(&mut room, 0, MemberId(2), 16);
    assert_eq!(room.at(0).view().members[2].ping_ms, Some(16));

    // Guest 1 also sees a single 60 ms spike to Guest 2 alongside steady 16 ms samples.
    record_pong(&mut room, 1, MemberId(2), 16);
    record_pong(&mut room, 1, MemberId(2), 60);
    record_pong(&mut room, 1, MemberId(2), 16);
    room.settle();

    room.propose(vec![]);
    let launched = room.taken(1);
    let [Output::LaunchRunner { plan, .. }] = &launched[..] else {
        panic!("{launched:?}");
    };
    assert_eq!(
        plan.delay, 2,
        "single outlier spike must not inflate delay above steady 16 ms (delay=2)"
    );

    // 2. Two-sample spike ([16, 60]) also rejects the upward outlier.
    let mut two_sample = Room::new(2);
    two_sample.pick_game(&[RomStatus::HasGame; 2]);
    record_pong(&mut two_sample, 0, MemberId(1), 60);
    record_pong(&mut two_sample, 0, MemberId(1), 16);
    two_sample.propose(vec![]);
    let launched = two_sample.taken(1);
    let [Output::LaunchRunner { plan, .. }] = &launched[..] else {
        panic!("{launched:?}");
    };
    assert_eq!(plan.delay, 2);

    // 3. Sustained high latency across a pair still sizes delay for the slowest pair.
    let mut slow = Room::new(3);
    slow.pick_game(&[RomStatus::HasGame; 3]);
    for _ in 0..3 {
        record_pong(&mut slow, 0, MemberId(1), 16);
        record_pong(&mut slow, 0, MemberId(2), 16);
        record_pong(&mut slow, 1, MemberId(2), 180);
    }
    slow.settle();
    slow.propose(vec![]);
    let launched = slow.taken(1);
    let [Output::LaunchRunner { plan, .. }] = &launched[..] else {
        panic!("{launched:?}");
    };
    assert_eq!(plan.delay, 7);
}

#[test]
fn cold_aot_negotiates_only_when_every_player_matches_and_refuses_mismatched_artifacts() {
    let cold_key = Hex([0x42; 32]);
    let other_key = Hex([0x99; 32]);

    // 1. All participating players report identical cold-AOT key -> plan uses cold Static AOT,
    //    and identical handshake offers (same ProgramArtifactIdentity / lane) are admitted.
    let mut room = Room::new(2);
    room.command(0, RoomCommand::SelectGame(game()));
    for id in 0..2 {
        room.at(id)
            .set_rom_status_with_cold_aot(game().rom_sha256, RomStatus::HasGame, Some(cold_key));
    }
    room.settle();
    room.propose(vec![]);
    for id in 0..2 {
        let launched = room.taken(id);
        let [Output::LaunchRunner { plan, .. }] = &launched[..] else {
            panic!("member {id} expected LaunchRunner, got {launched:?}");
        };
        assert_eq!(plan.cold_aot, Some(cold_key));
    }
    let cold_identity = SemanticIdentity {
        simulation_settings: SimulationPolicyDigest::from_bytes([0xA0; 32]),
        ..identity()
    };
    room.ready(0, cold_identity);
    room.ready(1, cold_identity);
    for id in 0..2 {
        assert!(room.taken(id).contains(&Output::StartRunner));
        assert_eq!(room.at(id).view().phase, MatchPhase::Playing);
    }

    // 2. One player lacks cold-AOT (or has a PlayObserved build so advertises None)
    //    -> plan falls back cleanly to Dynamic (`cold_aot: None`).
    let mut mixed = Room::new(2);
    mixed.command(0, RoomCommand::SelectGame(game()));
    mixed.at(0).set_rom_status_with_cold_aot(
        game().rom_sha256,
        RomStatus::HasGame,
        Some(cold_key),
    );
    mixed
        .at(1)
        .set_rom_status_with_cold_aot(game().rom_sha256, RomStatus::HasGame, None);
    mixed.settle();
    mixed.propose(vec![]);
    for id in 0..2 {
        let launched = mixed.taken(id);
        let [Output::LaunchRunner { plan, .. }] = &launched[..] else {
            panic!("member {id} expected LaunchRunner, got {launched:?}");
        };
        assert_eq!(plan.cold_aot, None);
    }

    // 3. Players advertise different cold-AOT keys (e.g. different engine revisions)
    //    -> plan falls back cleanly to Dynamic (`cold_aot: None`).
    let mut diff_keys = Room::new(2);
    diff_keys.command(0, RoomCommand::SelectGame(game()));
    diff_keys.at(0).set_rom_status_with_cold_aot(
        game().rom_sha256,
        RomStatus::HasGame,
        Some(cold_key),
    );
    diff_keys.at(1).set_rom_status_with_cold_aot(
        game().rom_sha256,
        RomStatus::HasGame,
        Some(other_key),
    );
    diff_keys.settle();
    diff_keys.propose(vec![]);
    for id in 0..2 {
        let launched = diff_keys.taken(id);
        let [Output::LaunchRunner { plan, .. }] = &launched[..] else {
            panic!("member {id} expected LaunchRunner, got {launched:?}");
        };
        assert_eq!(plan.cold_aot, None);
    }

    // 4. Even if both advertised the same cold-AOT key, a peer whose runner actually
    //    boots with a different ProgramArtifactIdentity (e.g. PlayObserved) or mixed lane
    //    (Dynamic vs NativeOverlays) is refused strictly before poll 0.
    let mut mismatch = Room::new(2);
    mismatch.command(0, RoomCommand::SelectGame(game()));
    for id in 0..2 {
        mismatch.at(id).set_rom_status_with_cold_aot(
            game().rom_sha256,
            RomStatus::HasGame,
            Some(cold_key),
        );
    }
    mismatch.settle();
    mismatch.propose(vec![]);
    let _ = (mismatch.taken(0), mismatch.taken(1));
    let observed_or_dynamic_identity = SemanticIdentity {
        simulation_settings: SimulationPolicyDigest::from_bytes([0xB1; 32]),
        ..identity()
    };
    mismatch.ready(0, cold_identity);
    mismatch.ready(1, observed_or_dynamic_identity);
    for id in 0..2 {
        let view = mismatch.at(id).view();
        assert_eq!(view.phase, MatchPhase::Lobby);
        assert!(matches!(
            view.outcome,
            Some(MatchOutcome::Refused(StartBlock::Mismatch {
                member: MemberId(1),
                field: IdentityField::SimulationSettings,
                ..
            }))
        ));
    }
}

#[test]
fn host_mute_chat_drops_muted_peer_chat_and_unmute_restores_it() {
    let mut room = Room::new(3);

    // Guest attempt to mute someone is rejected fail-closed.
    room.command(
        1,
        RoomCommand::SetPeerChatMuted {
            member: MemberId(2),
            muted: true,
        },
    );
    assert!(!room.at(0).view().member(MemberId(2)).unwrap().chat_muted);
    assert!(!room.at(2).view().member(MemberId(2)).unwrap().chat_muted);

    // Host mutes Member 1.
    room.command(
        0,
        RoomCommand::SetPeerChatMuted {
            member: MemberId(1),
            muted: true,
        },
    );
    for id in 0..3 {
        assert!(
            room.at(id).view().member(MemberId(1)).unwrap().chat_muted,
            "member {id} did not observe mute state"
        );
    }

    // Muted Member 1 trying to chat via RoomCommand is blocked locally.
    room.command(
        1,
        RoomCommand::Chat(ChatText::new("blocked local").unwrap()),
    );
    for id in [0, 2] {
        assert!(!room
            .at(id)
            .view()
            .chat
            .iter()
            .any(|line| line.text == "blocked local"));
    }

    // Even if a rogue Member 1 bypasses its local check and injects a raw Chat control
    // message, both Host and Member 2 drop it fail-closed.
    let now = room.now;
    let rogue = RoomMessage::Control(ControlMessage::Chat {
        text: ChatText::new("rogue spam").unwrap(),
    });
    room.at(0).receive(MemberId(1), rogue.clone(), now);
    room.at(2).receive(MemberId(1), rogue, now);
    for id in [0, 2] {
        assert!(!room
            .at(id)
            .view()
            .chat
            .iter()
            .any(|line| line.text == "rogue spam"));
    }

    // Host unmutes Member 1 -> chat flows again.
    room.command(
        0,
        RoomCommand::SetPeerChatMuted {
            member: MemberId(1),
            muted: false,
        },
    );
    assert!(!room.at(1).view().member(MemberId(1)).unwrap().chat_muted);
    room.command(1, RoomCommand::Chat(ChatText::new("back online").unwrap()));
    for id in 0..3 {
        assert!(room
            .at(id)
            .view()
            .chat
            .iter()
            .any(|line| line.text == "back online"));
    }
}

#[test]
fn host_kick_and_ban_emit_relay_outputs_cleanly_drop_mid_match_seat_and_reject_guests() {
    let mut room = Room::new(4);
    room.play(4);

    // Guest attempting KickPeer or BanPeer is rejected fail-closed with zero outputs.
    room.command(1, RoomCommand::KickPeer { member: MemberId(2) });
    room.command(2, RoomCommand::BanPeer { member: MemberId(0) });
    assert_eq!(room.taken(1), []);
    assert_eq!(room.taken(2), []);
    assert_eq!(room.at(0).view().members.len(), 4);

    // Supply poll 0 from all 4 players.
    for id in 0..4 {
        room.at(id)
            .lockstep()
            .unwrap()
            .local_input(sample(id, 0, 0x20 + u16::from(id)));
        room.at(id).flush_match_frame();
    }
    room.settle();

    // Host kicks Member 3 mid-match: emits Output::KickPeer and drops seat cleanly.
    room.command(0, RoomCommand::KickPeer { member: MemberId(3) });
    let host_outputs = room.taken(0);
    assert!(
        host_outputs.contains(&Output::KickPeer {
            member: MemberId(3)
        }),
        "expected Output::KickPeer, got {host_outputs:?}"
    );
    // Simulate relay closing Member 3 and sending PeerLeft(3) to survivors.
    room.services.remove(&3);
    room.queue.retain(|(_, to, _)| *to != 3);
    room.settle();
    assert_eq!(room.at(0).view().members.len(), 3);
    assert!(matches!(
        room.at(0).view().outcome,
        Some(MatchOutcome::RunnerGone {
            reason: GoneReason::Kicked,
            ..
        })
    ));

    // Survivors advance poll 0 and poll 1 with zero desyncs; P4 is idle at poll 1.
    for id in [0, 1, 2] {
        let lockstep = room.at(id).lockstep().unwrap();
        assert!(lockstep.remote_input().is_some());
        lockstep.remote_input_sent();
        lockstep.local_input(sample(id, 1, 0x33));
        room.at(id).flush_match_frame();
    }
    room.settle();
    for id in [0, 1, 2] {
        let bundle = room.at(id).lockstep().unwrap().remote_input().unwrap();
        assert_eq!(
            bundle.input(Seat::ALL[3].port()),
            Some(ContInput::default())
        );
    }

    // Host bans Member 2: emits Output::BanPeer and removes Member 2 from roster.
    room.command(0, RoomCommand::BanPeer { member: MemberId(2) });
    assert!(room
        .taken(0)
        .contains(&Output::BanPeer {
            member: MemberId(2)
        }));
    assert_eq!(room.at(0).view().members.len(), 2);
}

#[test]
fn lag_switch_stall_attributes_stalled_peer_past_grace_and_evicts_at_timeout_even_while_pinging() {
    let mut room = Room::new(4);
    room.play(4);

    // Players 0, 1, and 2 supply poll 0; Player 3 (lag-switching) stops sending
    // lockstep inputs while still answering Ping/Pong every second!
    for id in [0, 1, 2] {
        room.at(id)
            .lockstep()
            .unwrap()
            .local_input(sample(id, 0, 0x40 + u16::from(id)));
        room.at(id).flush_match_frame();
    }
    room.settle();

    // Start stall detection at t = 0.
    let start = room.now;
    for id in 0..4 {
        room.at(id).tick(start);
    }
    room.settle();
    assert_eq!(room.at(0).view().stall, None);

    // At t = 1s (< STALL_GRACE): still within grace window, no UI stall flicker.
    room.now = start + Duration::from_secs(1);
    let now = room.now;
    for id in 0..4 {
        room.at(id).tick(now);
    }
    room.settle();
    assert_eq!(room.at(0).view().stall, None);

    // At t = 2s (>= STALL_GRACE): stall attributed specifically to Member 3!
    room.now = start + Duration::from_secs(2);
    let now = room.now;
    for id in 0..4 {
        room.at(id).tick(now);
    }
    room.settle();
    let host_view = room.at(0).view();
    let stall = host_view
        .stall
        .as_ref()
        .expect("expected stall attribution past STALL_GRACE");
    assert_eq!(stall.poll, 0);
    assert_eq!(stall.members, vec![MemberId(3)]);
    assert!(stall.paused);
    assert!(host_view.member(MemberId(3)).unwrap().stalled);
    assert!(!host_view.member(MemberId(1)).unwrap().stalled);
    let hud_text = host_view.explain_stall().unwrap();
    assert!(
        hud_text.contains("Player 4") && hud_text.contains("paused"),
        "hud_text={hud_text:?}"
    );

    // Continue ticking all 4 peers (including Member 3 responding to Ping/Pong!)
    // up to STALL_EVICT_LIMIT: host evicts Member 3 despite live Ping/Pong traffic.
    for sec in 3..=10 {
        room.now = start + Duration::from_secs(sec);
        let now = room.now;
        for id in 0..4 {
            room.at(id).tick(now);
        }
        room.settle();
    }

    // Member 3 was evicted with GoneReason::Stalled; remaining 3 players unpause
    // and immediately get poll 0 with P4 idle!
    let view = room.at(0).view();
    assert_eq!(view.stall, None);
    assert!(matches!(
        view.outcome,
        Some(MatchOutcome::RunnerGone {
            reason: GoneReason::Stalled,
            ..
        })
    ));
    for id in [0, 1, 2] {
        assert_eq!(room.at(id).view().phase, MatchPhase::Playing);
        let bundle = room.at(id).lockstep().unwrap().remote_input().unwrap();
        assert_eq!(
            bundle.input(Seat::ALL[3].port()),
            Some(ContInput::default())
        );
    }
}

fn synced(label: &str) -> OnlineCheatsPolicy {
    OnlineCheatsPolicy::HostSynced(
        super::super::HostSyncedCheats::new(format!("[{label}]\n80100000 0001\n"), Hex([7; 32]))
            .unwrap(),
    )
}

fn set_cheats(policy: OnlineCheatsPolicy) -> RoomCommand {
    RoomCommand::SetCheats {
        rom: game().rom_sha256,
        policy,
    }
}

#[test]
fn online_cheats_require_host_and_current_consent_before_membership_and_start() {
    let mut room = Room::new(1);
    room.pick_game(&[RomStatus::HasGame]);
    assert_eq!(room.at(0).view().cheats, OnlineCheatsPolicy::Disallowed);
    room.connect(1);
    room.held_hello.insert(
        1,
        vec![Output::Send {
            to: MemberId::HOST,
            message: RoomMessage::Control(ControlMessage::Preview),
        }],
    );
    room.notice(1);
    room.settle();
    let off = room.at(1).view().review_policy.unwrap();
    assert!(room.at(0).roster().member(MemberId(1)).is_none());
    room.command(0, set_cheats(synced("Boost")));
    room.command(1, RoomCommand::ConfirmPolicy(off));
    assert!(room.at(0).roster().member(MemberId(1)).is_none());
    let binding = room.at(1).view().review_policy.unwrap();
    room.command(1, RoomCommand::ConfirmPolicy(binding));
    room.at(1)
        .set_rom_status(game().rom_sha256, RomStatus::HasGame);
    room.settle();
    room.command(1, set_cheats(synced("Other")));
    assert_eq!(room.at(0).view().cheats, synced("Boost"));
    assert_eq!(room.at(0).start_block(), None);
    room.command(0, set_cheats(synced("Renamed")));
    assert_eq!(
        room.at(0).start_block(),
        Some(StartBlock::ReviewingCheats {
            member: MemberId(1)
        })
    );
    let new = room.at(1).view().review_policy.unwrap();
    assert_ne!(new, binding);
    room.command(1, RoomCommand::ConfirmPolicy(new));
    room.propose(vec![]);
    room.command(0, set_cheats(OnlineCheatsPolicy::Disallowed));
    for id in 0..2 {
        assert_eq!(room.at(id).view().cheats, synced("Renamed"));
        room.ready(id, identity());
    }
    for id in 0..2 {
        assert!(room.taken(id).contains(&Output::StartRunner));
    }
    room.command(0, RoomCommand::EndMatch);
    room.command(0, RoomCommand::SelectGame(game()));
    assert_eq!(room.at(1).view().cheats, OnlineCheatsPolicy::Disallowed);
}

#[test]
fn online_cheats_mismatched_simulation_digest_stops_both_runners() {
    let mut room = Room::new(2);
    room.pick_game(&[RomStatus::HasGame; 2]);
    room.command(0, set_cheats(synced("Boost")));
    let binding = room.at(1).view().review_policy.unwrap();
    room.command(1, RoomCommand::ConfirmPolicy(binding));
    room.propose(vec![]);
    room.ready(0, identity());
    room.ready(
        1,
        SemanticIdentity {
            simulation_settings: SimulationPolicyDigest::from_bytes([0xee; 32]),
            ..identity()
        },
    );
    for id in 0..2 {
        let outputs = room.taken(id);
        assert!(outputs.contains(&Output::StopRunner));
        assert!(!outputs.contains(&Output::StartRunner));
    }
}

#[test]
fn online_cheats_reject_stale_approval_and_mismatched_ready_binding() {
    let mut room = Room::new(2);
    room.pick_game(&[RomStatus::HasGame; 2]);
    room.command(0, set_cheats(synced("Boost")));
    let first = room.at(1).view().review_policy.unwrap();
    room.command(1, RoomCommand::ConfirmPolicy(first));

    // A rate-limited roster can coalesce Off then On into a single update.
    let now = room.now;
    room.at(0)
        .command(set_cheats(OnlineCheatsPolicy::Disallowed), now);
    room.at(0).take_outputs();
    room.command(0, set_cheats(synced("Boost")));
    let current = room.at(1).view().review_policy.unwrap();
    assert_ne!(current, first);
    room.command(1, RoomCommand::ConfirmPolicy(current));
    room.propose(vec![]);
    room.ready(0, identity());
    room.at(0).receive(
        MemberId(1),
        RoomMessage::Control(ControlMessage::MatchReady {
            id: MATCH,
            binding: first,
            offer: crate::hex(
                &WireDatagram::HandshakeOffer {
                    peer: NetplayPeer::Host,
                    config: runner_offer(1, identity()),
                }
                .encode(),
            ),
        }),
        now,
    );
    room.settle();
    for id in 0..2 {
        assert_eq!(room.at(id).view().phase, MatchPhase::Lobby);
        assert!(!room.taken(id).contains(&Output::StartRunner));
    }
}

#[test]
fn v5_set_ready_toggles_and_resets_on_seat_change_rom_change_and_match_end() {
    assert_eq!(ROOM_PROTOCOL_VERSION, 5);
    let mut room = Room::new(3);
    room.pick_game(&[RomStatus::HasGame, RomStatus::HasGame, RomStatus::MissingGame]);

    // Seated members with the ROM can toggle ready; missing-ROM member cannot.
    room.command(0, RoomCommand::SetReady(true));
    room.command(1, RoomCommand::SetReady(true));
    room.command(2, RoomCommand::SetReady(true));
    assert!(room.at(0).view().member(MemberId(0)).unwrap().ready);
    assert!(room.at(0).view().member(MemberId(1)).unwrap().ready);
    assert!(!room.at(0).view().member(MemberId(2)).unwrap().ready);
    assert!(room.at(1).view().member(MemberId(1)).unwrap().ready);

    // Untoggling ready clears it cleanly.
    room.command(1, RoomCommand::SetReady(false));
    assert!(!room.at(0).view().member(MemberId(1)).unwrap().ready);
    room.command(1, RoomCommand::SetReady(true));
    assert!(room.at(0).view().member(MemberId(1)).unwrap().ready);

    // Seat swap resets ready for both affected members.
    room.command(
        0,
        RoomCommand::AssignSeat {
            member: MemberId(0),
            seat: Seat::from_number(2),
        },
    );
    assert!(!room.at(0).view().member(MemberId(0)).unwrap().ready);
    assert!(!room.at(0).view().member(MemberId(1)).unwrap().ready);

    // Spectator (seat: None) cannot toggle ready.
    room.command(1, RoomCommand::RequestSeat(None));
    room.command(1, RoomCommand::SetReady(true));
    assert!(!room.at(0).view().member(MemberId(1)).unwrap().ready);

    // Put everyone back in seats with ROM and ready up, then verify SelectGame resets ready.
    room.command(1, RoomCommand::RequestSeat(Seat::from_number(1)));
    room.command(0, RoomCommand::SetReady(true));
    room.command(1, RoomCommand::SetReady(true));
    assert!(room.at(0).view().member(MemberId(0)).unwrap().ready);
    assert!(room.at(0).view().member(MemberId(1)).unwrap().ready);

    room.pick_game(&[RomStatus::HasGame; 3]);
    assert!(!room.at(0).view().member(MemberId(0)).unwrap().ready);
    assert!(!room.at(0).view().member(MemberId(1)).unwrap().ready);

    // Ready up again, run a match, and verify MatchEnd resets ready for everyone.
    room.command(0, RoomCommand::SetReady(true));
    room.command(1, RoomCommand::SetReady(true));
    room.command(2, RoomCommand::SetReady(true));
    room.propose(vec![]);
    for id in 0..3 {
        room.ready(id, identity());
    }
    assert_eq!(room.at(0).view().phase, MatchPhase::Playing);
    room.command(0, RoomCommand::EndMatch);
    assert_eq!(room.at(0).view().phase, MatchPhase::Lobby);
    for id in 0..3 {
        assert!(
            !room.at(0).view().member(MemberId(id)).unwrap().ready,
            "member {id} ready must reset on match end"
        );
        assert!(
            !room.at(1).view().member(MemberId(id)).unwrap().ready,
            "guest view member {id} ready must reset on match end"
        );
    }
}

#[test]
fn chat_entry_enriches_sender_seat_and_receipt_timestamp_locally() {
    let mut room = Room::new(2);
    room.command(1, RoomCommand::Chat(ChatText::new("Ready!").unwrap()));
    room.command(0, RoomCommand::Chat(ChatText::new("Let's race").unwrap()));

    let host_chat = &room.at(0).view().chat;
    let guest_msg = host_chat
        .iter()
        .find(|entry| entry.text == "Ready!")
        .expect("guest chat received");
    assert_eq!(guest_msg.seat, Seat::from_number(2));
    assert!(guest_msg.received_at_unix_secs > 0);

    let host_msg = host_chat
        .iter()
        .find(|entry| entry.text == "Let's race")
        .expect("host chat recorded");
    assert_eq!(host_msg.seat, Seat::from_number(1));
    assert!(host_msg.received_at_unix_secs > 0);

    let notice = host_chat
        .iter()
        .find(|entry| entry.author.is_none())
        .expect("system join notice");
    assert_eq!(notice.seat, None);
    assert!(notice.received_at_unix_secs > 0);
}
