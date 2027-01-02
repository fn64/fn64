//! Negotiation and the speculation coordinator over the in-memory room, with a
//! synthetic game. `fn64-session` runs the same coordinator on a real one.

use super::*;
use crate::room::speculation::*;
use fn64_runtime::{ControllerPort, ControllerPortSet};
use std::ops::Range;

const FRAME: Duration = Duration::from_micros(16_667);

/// A game whose whole state is a hash of every pad it consumed. It polls once
/// per field and keeps the four polls a real engine would.
struct Game {
    ports: ControllerPortSet,
    horizon: u64,
    polls: Vec<Poll>,
    first: u64,
    next: u64,
    state: u64,
    phase: u8,
}

#[derive(Clone, Default)]
struct Poll {
    authority: [Option<ContInput>; 4],
    used: Option<[ContInput; 4]>,
    before: u64,
    after: u64,
}

impl Game {
    fn new(ports: ControllerPortSet, fields: u8) -> Self {
        Self {
            ports,
            horizon: fields.into(),
            polls: vec![Poll::default(); 4096],
            first: 0,
            next: 0,
            state: 0xcbf2_9ce4_8422_2325,
            phase: 0,
        }
    }

    fn confirmed(&self, poll: u64) -> bool {
        let entry = &self.polls[poll as usize];
        self.ports.iter().map(ControllerPort::index).all(|seat| {
            let authority = entry.authority[seat];
            authority.is_some() && entry.used.is_none_or(|used| authority == Some(used[seat]))
        })
    }

    fn play(&mut self, poll: u64) {
        let last = match poll {
            0 => [ContInput::default(); 4],
            _ => self.polls[poll as usize - 1].used.unwrap(),
        };
        let entry = &mut self.polls[poll as usize];
        entry.before = self.state;
        let used = std::array::from_fn(|seat| entry.authority[seat].unwrap_or(last[seat]));
        entry.used = Some(used);
        for byte in used.iter().flat_map(|pad| pad_bytes(*pad)) {
            self.state = (self.state ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
        entry.after = self.state;
    }
}

fn digest(state: u64) -> SimulationStateDigest {
    SimulationStateDigest::from_bytes(std::array::from_fn(|i| state.to_le_bytes()[i % 8]))
}

impl SpeculativeEngine for Game {
    type Error = std::convert::Infallible;

    fn window(&self) -> Range<u64> {
        self.first..self.first + 4
    }

    fn submit(
        &mut self,
        poll: u64,
        port: ControllerPort,
        pad: ContInput,
    ) -> Result<bool, Self::Error> {
        assert!(self.window().contains(&poll));
        let entry = &mut self.polls[poll as usize];
        assert_eq!(entry.authority[port.index()].replace(pad), None);
        Ok(entry.used.is_some_and(|used| used[port.index()] != pad))
    }

    fn advance(&mut self) -> Result<Progress, Self::Error> {
        let wrong = (self.first..self.next).find(|&poll| {
            let entry = &self.polls[poll as usize];
            let used = entry.used.unwrap();
            (0..4).any(|seat| entry.authority[seat].is_some_and(|pad| pad != used[seat]))
        });
        if let Some(poll) = wrong {
            self.state = self.polls[poll as usize].before;
            (poll..self.next).for_each(|poll| self.play(poll));
        }
        if let Some(poll) = (self.first..self.next).find(|&poll| !self.confirmed(poll)) {
            // One poll per field, committed before that field's edge.
            let elapsed = self.next - poll - u64::from(self.phase == 2);
            if elapsed >= self.horizon {
                return Ok(Progress::Stalled(poll));
            }
        }
        let poll = self.next;
        let progress = match self.phase {
            0 => Progress::Waiting(poll),
            1 if self.horizon == 0 && !self.confirmed(poll) => return Ok(Progress::Stalled(poll)),
            1 => {
                self.play(poll);
                self.next += 1;
                Progress::Committed(poll)
            }
            _ => Progress::Field,
        };
        self.phase = (self.phase + 1) % 3;
        Ok(progress)
    }

    fn drain_confirmed(&mut self, publish: &mut dyn FnMut(u64, SimulationStateDigest)) {
        while self.first < self.next && self.confirmed(self.first) {
            publish(self.first, digest(self.polls[self.first as usize].after));
            self.first += 1;
        }
    }
}

fn held(poll: u64, port: ControllerPort) -> ContInput {
    ContInput {
        button: (poll as u16).wrapping_mul(0x101) ^ u16::from(port.wire_index()),
        stick_x: poll as i8,
        stick_y: port.wire_index() as i8,
    }
}

/// What everyone must publish when `idle` seats stop at their given poll.
fn reference(
    ports: ControllerPortSet,
    polls: u64,
    idle: &[(u8, u64)],
) -> Vec<SimulationStateDigest> {
    let mut game = Game::new(ports, 0);
    (0..polls)
        .map(|poll| {
            for port in ports.iter() {
                let gone = |&(id, from): &(u8, u64)| id == port.wire_index() && poll >= from;
                let pad = match poll == 0 || idle.iter().any(gone) {
                    true => ContInput::default(),
                    false => held(poll, port),
                };
                game.polls[poll as usize].authority[port.index()] = Some(pad);
            }
            game.play(poll);
            digest(game.state)
        })
        .collect()
}

struct Player {
    id: u8,
    game: Game,
    speculation: Speculation,
    digests: Vec<SimulationStateDigest>,
    stalls: Vec<Stall>,
}

/// Sender, receiver and bytes.
type Packet = (u8, u8, Vec<u8>);

/// A playing room whose relay delays every match frame by whole fields, each
/// on its own, so frames from one sender overtake each other.
struct Party {
    room: Room,
    players: Vec<Player>,
    field: u64,
    transit: Vec<(u64, u64, Packet)>,
    seed: u64,
    sent: BTreeSet<(u8, u64)>,
    overtaken: bool,
}

impl Party {
    fn new(members: u8, fields: u8) -> Self {
        Self::start(Room::new(members), members, fields)
    }

    fn start(mut room: Room, members: u8, fields: u8) -> Self {
        for id in 0..members {
            room.at(id).set_rollback_support(MAX_SPECULATIVE_FIELDS);
        }
        room.command(0, rollback(fields));
        room.play(members);
        Self::playing(room, members, fields)
    }

    /// The same room with one more member, whose app predates rollback and who
    /// watches without the game. Returns how many messages it could not read.
    fn beside_older_watcher(members: u8, fields: u8) -> (Self, usize) {
        let mut room = Room::new(members + 1);
        room.command(members, RoomCommand::RequestSeat(None));
        room.older = Some(members);
        for id in 0..members {
            room.at(id).set_rollback_support(MAX_SPECULATIVE_FIELDS);
        }
        room.command(0, rollback(fields));
        let mut roms = vec![RomStatus::HasGame; members.into()];
        roms.push(RomStatus::MissingGame);
        room.pick_game(&roms);
        room.command(0, RoomCommand::StartMatch);
        assert_eq!(room.taken(0), [Output::ReadSaves]);
        let now = room.now;
        room.at(0).propose_match(MATCH, vec![], now);
        room.collect();
        // Before rollback a proposal had no such field, and unknown ones fail.
        let sent = room.queue.len();
        room.queue.retain(|(_, to, bytes)| {
            let field = b"max_speculative_fields";
            *to != members || !bytes.windows(field.len()).any(|word| word == field)
        });
        let unread = room.dropped_by_older + sent - room.queue.len();
        room.settle();
        for id in 0..members {
            room.ready(id, identity());
        }
        for id in 0..members {
            assert!(room.taken(id).contains(&Output::StartRunner), "member {id}");
        }
        (Self::playing(room, members, fields), unread)
    }

    fn playing(mut room: Room, members: u8, fields: u8) -> Self {
        let players = (0..members)
            .map(|id| {
                let service = room.at(id);
                assert_eq!(service.speculative_fields(), fields);
                let plan = &service.active.as_ref().unwrap().plan;
                let local = plan.player(MemberId(id)).unwrap().ports();
                Player {
                    id,
                    game: Game::new(plan.ports(), fields),
                    speculation: Speculation::new(plan.ports(), local, plan.delay),
                    digests: Vec::new(),
                    stalls: Vec::new(),
                }
            })
            .collect();
        Self {
            room,
            players,
            field: 0,
            transit: Vec::new(),
            seed: 0x9e37_79b9_7f4a_7c15,
            sent: BTreeSet::new(),
            overtaken: false,
        }
    }

    fn random(&mut self) -> u64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        self.seed
    }

    /// Play one field everywhere. `latency` gives each frame's fields in
    /// transit from its sender and a random number; `None` loses it.
    fn field(&mut self, latency: impl Fn(u64, u8, u64) -> Option<u64>) {
        self.transit.sort_by_key(|(due, order, _)| (*due, *order));
        while let Some((due, _, _)) = self.transit.first() {
            if *due > self.field {
                break;
            }
            let (_, _, packet) = self.transit.remove(0);
            self.room.deliver(packet);
        }
        self.room.settle();
        for player in &mut self.players {
            let Some(log) = self.room.services.get_mut(&player.id).unwrap().lockstep() else {
                continue;
            };
            loop {
                let step = player
                    .speculation
                    .step(&mut player.game, log, held)
                    .unwrap();
                match step {
                    Step::Ran(Progress::Field) => break,
                    Step::Ran(_) => (),
                    Step::Stalled(stall) => {
                        if stall.steps == 1 {
                            player.stalls.push(stall);
                        }
                        break;
                    }
                }
            }
            while let Some((poll, report)) = log.state_report() {
                let StateReport::Agreed(digest) = report else {
                    panic!("member {} diverged at {poll}: {report:?}", player.id);
                };
                assert_eq!(poll, player.digests.len() as u64);
                player.digests.push(digest);
                log.state_reported();
            }
        }
        self.room.now += FRAME;
        let now = self.room.now;
        for service in self.room.services.values_mut() {
            service.flush_match_frame();
            service.tick(now);
        }
        self.room.collect();
        for packet in std::mem::take(&mut self.room.queue) {
            let (from, to, bytes) = &packet;
            let RoomMessage::Frame { frame, .. } = RoomMessage::decode(bytes).unwrap() else {
                self.room.queue.push_back(packet);
                continue;
            };
            if *to == u8::from(*from == 0) {
                for (poll, _) in &frame.inputs {
                    assert!(
                        self.sent.insert((*from, *poll)),
                        "poll {poll} was sent twice"
                    );
                }
            }
            let (from, to) = (*from, *to);
            let random = self.random();
            if let Some(fields) = latency(self.field, from, random) {
                let due = self.field + fields;
                let earlier = |(at, order, (f, t, _)): &(u64, u64, (u8, u8, _))| {
                    (*f, *t) == (from, to) && (*at, *order) > (due, random)
                };
                self.overtaken |= self.transit.iter().any(earlier);
                self.transit.push((due, random, packet));
            }
        }
        self.room.settle();
        self.field += 1;
    }

    fn corrections(&self) -> Vec<u64> {
        let stats = self.players.iter().map(|player| player.speculation.stats());
        stats.map(|stats| stats.corrections).collect()
    }

    fn ports(&self) -> ControllerPortSet {
        self.players[0].game.ports
    }
}

fn rollback(max_speculative_fields: u8) -> RoomCommand {
    RoomCommand::SetRollback {
        max_speculative_fields,
    }
}

fn proposed(room: &mut Room, members: u8) -> (u8, u8) {
    room.pick_game(&vec![RomStatus::HasGame; members.into()]);
    room.outputs.clear();
    room.propose(vec![]);
    let host = room.at(0);
    let delay = host.active.as_ref().unwrap().plan.delay;
    let fields = host.speculative_fields();
    for id in 1..members {
        let active = room.at(id).active.as_ref().unwrap();
        assert_eq!(active.plan.delay, delay);
        assert_eq!(active.max_speculative_fields, fields);
    }
    (fields, delay)
}

#[test]
fn rollback_needs_the_hosts_opt_in_and_every_players_support() {
    let lockstep = (0, delay_for(0));
    let cases = [
        ("nobody asked", [2u8; 4], None, lockstep),
        ("asked, unsupported", [0; 4], Some(2), lockstep),
        ("one guest without it", [2, 2, 0, 2], Some(2), lockstep),
        ("the host without it", [0, 2, 2, 2], Some(2), lockstep),
        ("everyone", [2; 4], Some(2), (2, 1)),
        ("the weakest member decides", [2, 2, 1, 2], Some(2), (1, 1)),
        ("the room decides", [2; 4], Some(1), (1, 1)),
    ];
    for (name, support, wanted, expected) in cases {
        for members in [2, 4] {
            let mut room = Room::new(members);
            for id in 0..members {
                room.at(id).set_rollback_support(support[usize::from(id)]);
            }
            if let Some(fields) = wanted {
                room.command(0, rollback(fields));
            }
            let counted = &support[..members.into()];
            let expected = match (wanted, counted.iter().min()) {
                (Some(wanted), Some(&least)) if wanted.min(least) != 0 => (wanted.min(least), 1),
                _ if members == 2 => lockstep,
                _ => expected,
            };
            assert_eq!(proposed(&mut room, members), expected, "{name}, {members}");
        }
    }
}

#[test]
fn rollback_covers_late_joiners_watchers_and_changes_of_support() {
    let mut room = Room::new(2);
    for id in 0..2 {
        room.at(id).set_rollback_support(2);
    }
    // Neither a guest nor an impossible horizon can opt the room in.
    room.command(1, rollback(2));
    room.command(0, rollback(3));
    assert_eq!(room.at(0).rollback_wanted, 0);
    room.command(0, rollback(2));
    room.join(2);
    // A watcher's runner also plays the match, so it counts.
    room.command(2, RoomCommand::RequestSeat(None));
    assert_eq!(proposed(&mut room, 3), (0, 2));
    // Too late for the running match.
    room.command(0, rollback(0));
    assert_eq!(room.at(0).rollback_wanted, 2);
    room.command(0, RoomCommand::EndMatch);
    room.at(2).set_rollback_support(2);
    room.settle();
    assert_eq!(proposed(&mut room, 3), (2, 1));
    room.command(0, RoomCommand::EndMatch);
    room.command(0, rollback(0));
    assert_eq!(proposed(&mut room, 3), (0, 2));
}

#[test]
fn another_rollback_version_plays_delayed_lockstep() {
    let mut room = Room::new(2);
    room.at(0).set_rollback_support(2);
    room.command(0, rollback(2));
    let now = room.now;
    let support = |version| {
        RoomMessage::Control(ControlMessage::RollbackSupport {
            version,
            max_speculative_fields: 2,
        })
    };
    room.at(0).receive(MemberId(1), support(2), now);
    assert_eq!(room.at(0).peers[&MemberId(1)].rollback, 0);
    room.at(0).receive(MemberId(1), support(1), now);
    assert_eq!(room.at(0).peers[&MemberId(1)].rollback, 2);
    // No peer can store a horizon this engine could not play.
    for claimed in [3, u8::MAX] {
        let support = RoomMessage::Control(ControlMessage::RollbackSupport {
            version: ROLLBACK_CAPABILITY_VERSION,
            max_speculative_fields: claimed,
        });
        room.at(0).receive(MemberId(1), support, now);
        let stored = room.at(0).peers[&MemberId(1)].rollback;
        assert_eq!(stored, MAX_SPECULATIVE_FIELDS, "{claimed}");
    }
    // A newer host gets no answer from this version.
    room.at(1).set_rollback_support(2);
    room.at(1).take_outputs();
    let probe = RoomMessage::Control(ControlMessage::RollbackProbe { version: 2 });
    room.at(1).receive(MemberId::HOST, probe, now);
    assert_eq!(room.at(1).take_outputs(), []);
}

#[test]
fn a_member_refuses_speculation_it_never_offered() {
    let mut room = Room::new(2);
    room.at(0).set_rollback_support(2);
    room.command(0, rollback(2));
    let host = room.at(0);
    host.peers.get_mut(&MemberId(1)).unwrap().rollback = 2;
    room.pick_game(&[RomStatus::HasGame; 2]);
    room.propose(vec![]);
    assert!(room.at(1).is_closed());
}

/// Every control message between members, as an older app would parse it.
fn wire_log(room: &mut Room, run: impl FnOnce(&mut Room)) -> Vec<String> {
    room.log = Some(Vec::new());
    run(room);
    let log = room.log.take().unwrap();
    log.iter()
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .collect()
}

fn play_lockstep(room: &mut Room, members: u8, polls: u64) {
    for poll in 0..polls {
        for id in 0..members {
            let lockstep = room.at(id).lockstep().unwrap();
            lockstep.local_input(sample(id, poll, poll as u16 + 1));
            lockstep.local_digest(poll, digest(poll));
            room.at(id).flush_match_frame();
        }
        room.settle();
        for id in 0..members {
            let lockstep = room.at(id).lockstep().unwrap();
            let remote = lockstep.remote_input().expect("every pad arrived");
            assert_eq!(remote.poll_ordinal().get(), poll);
            lockstep.remote_input_sent();
            let (at, report) = lockstep.state_report().unwrap();
            assert_eq!((at, report), (poll, StateReport::Agreed(digest(poll))));
            lockstep.state_reported();
        }
    }
}

#[test]
fn delayed_lockstep_is_unchanged_on_the_wire_and_with_an_older_member() {
    for members in [2, 4] {
        // Full support changes nothing until the host opts in.
        let mut logs = [0, 2].map(|support| {
            let mut room = Room::new(members);
            for id in 0..members {
                room.at(id).set_rollback_support(support);
            }
            wire_log(&mut room, |room| {
                room.play(members);
                play_lockstep(room, members, 30);
            })
        });
        assert!(!logs[0].is_empty());
        for log in &mut logs {
            log.retain(|message| !message.contains("\"offer\""));
        }
        assert_eq!(logs[0], logs[1]);

        // An app from before rollback cannot decode the probe and drops it.
        let mut room = Room::new(members);
        for id in 0..members - 1 {
            room.at(id).set_rollback_support(2);
        }
        room.older = Some(members - 1);
        let log = wire_log(&mut room, |room| {
            room.command(0, rollback(2));
            room.play(members);
            play_lockstep(room, members, 30);
        });
        assert_eq!(room.at(0).speculative_fields(), 0);
        assert_eq!(room.dropped_by_older, 1);
        assert!(!log
            .iter()
            .any(|message| message.contains("max_speculative_fields\":0")));
        let propose = log.iter().find(|m| m.contains("match-propose")).unwrap();
        assert!(!propose.contains("speculative"));
    }
}

#[test]
fn late_and_reordered_input_is_corrected_exactly() {
    for members in [2, 4] {
        for fields in [1, 2] {
            let mut party = Party::new(members, fields);
            for _ in 0..240 {
                // A pad lands 1 field after its poll when on time.
                party.field(|_, _, random| Some(1 + random % (u64::from(fields) + 1)));
            }
            assert!(party.overtaken);
            assert!(party.corrections().iter().all(|&count| count > 50));
            let expected = reference(party.ports(), 300, &[]);
            for player in &party.players {
                assert_eq!(player.speculation.stats().stalls, 0);
                assert!(player.digests.len() > 220);
                assert_eq!(player.digests[..], expected[..player.digests.len()]);
            }
        }
    }
}

#[test]
fn a_watcher_predicts_and_corrects_without_sending_input() {
    let mut room = Room::new(3);
    room.command(2, RoomCommand::RequestSeat(None));
    let mut party = Party::start(room, 3, 2);
    for _ in 0..120 {
        party.field(|_, _, random| Some(1 + random % 3));
    }
    assert!(!party.sent.iter().any(|(member, _)| *member == 2));
    assert!(party.corrections().iter().all(|&count| count > 20));
    let expected = reference(party.ports(), 300, &[]);
    for player in &party.players {
        assert!(player.digests.len() > 100);
        assert_eq!(player.digests[..], expected[..player.digests.len()]);
    }
}

/// A watcher without the game has no runner, so it has no say in the horizon.
/// An app from before rollback also cannot read the speculative proposal.
#[test]
fn an_older_watcher_without_the_game_stays_while_the_players_speculate() {
    let watcher = MemberId(2);
    let (mut party, unread) = Party::beside_older_watcher(2, 2);
    assert_eq!(unread, 2, "the probe and the proposal");
    let phase = |party: &mut Party| party.room.at(2).view().phase;
    for field in 0..120 {
        party.field(|_, _, random| Some(1 + random % 3));
        assert!(!party.room.at(2).is_closed(), "field {field}");
        assert!(party.room.at(0).peers.contains_key(&watcher));
        assert!(matches!(phase(&mut party), MatchPhase::OthersPlaying));
        assert!(party.room.at(2).lockstep().is_none());
    }
    assert_eq!(party.room.at(0).peers[&watcher].rollback, 0);
    assert!(!party.sent.iter().any(|(member, _)| *member == 2));
    assert!(party.overtaken);
    assert!(party.corrections().iter().all(|&count| count > 20));
    let expected = reference(party.ports(), 300, &[]);
    for player in &party.players {
        assert_eq!(player.speculation.stats().stalls, 0);
        assert!(player.digests.len() > 100);
        assert_eq!(player.digests[..], expected[..player.digests.len()]);
    }
    party.room.command(0, RoomCommand::EndMatch);
    assert!(!party.room.at(2).is_closed());
    assert!(!matches!(phase(&mut party), MatchPhase::OthersPlaying));
}

#[test]
fn input_beyond_the_horizon_stalls_and_then_recovers() {
    for members in [2, 4] {
        let mut party = Party::new(members, 2);
        for field in 0..120 {
            // Member 1's frames of one moment take 9 fields, and overtaken
            // frames behind them do not help: they are past the gap.
            party.field(|_, from, _| Some(if field == 40 && from == 1 { 9 } else { 1 }));
        }
        let expected = reference(party.ports(), 300, &[]);
        for player in &party.players {
            if player.id != 1 {
                let stall = player.stalls[0];
                assert_eq!(stall.missing.iter().next(), Some(ControllerPort::PORT_2));
                assert!(player.speculation.stats().stalled_steps >= 5);
            }
            assert_eq!(player.speculation.stall(), None);
            assert!(player.digests.len() > 100);
            assert_eq!(player.digests[..], expected[..player.digests.len()]);
        }
    }
}

#[test]
fn a_member_that_never_returns_is_evicted_and_the_rest_play_on() {
    for members in [2, 4] {
        let mut party = Party::new(members, 2);
        let silent = members - 1;
        let fields = 40 + STALL_EVICT_LIMIT.as_micros() as u64 / 16_667 + 90;
        let mut waited = false;
        for _ in 0..fields {
            party.field(|field, from, _| (from != silent || field < 40).then_some(1));
            waited |= party.room.at(0).view().stall.is_some();
        }
        // The room named the member before it gave up on it.
        assert!(waited);
        let host = party.room.at(0);
        assert!(!host
            .active
            .as_ref()
            .unwrap()
            .playing
            .contains(&MemberId(silent)));
        // Its last frame left at field 39 and carried the pad for poll 40.
        let expected = reference(party.ports(), 300, &[(silent, 41)]);
        for player in party.players.iter().filter(|player| player.id != silent) {
            assert!(player.speculation.stats().stalls >= 1);
            assert_eq!(player.speculation.stall(), None);
            assert!(player.digests.len() > 100, "{}", player.digests.len());
            assert_eq!(player.digests[..], expected[..player.digests.len()]);
        }
    }
}

#[test]
fn ending_the_match_releases_a_stalled_member() {
    let mut party = Party::new(2, 2);
    for _ in 0..30 {
        party.field(|field, from, _| (from == 0 || field < 10).then_some(1));
    }
    assert!(party.players[0].speculation.stall().is_some());
    party.room.command(0, RoomCommand::EndMatch);
    for id in 0..2 {
        assert!(party.room.at(id).lockstep().is_none());
        assert!(party.room.taken(id).contains(&Output::StopRunner));
    }
}

#[test]
fn input_past_a_gap_stays_hidden_until_it_cannot_be_taken_back() {
    let mut party = Party::new(4, 2);
    let frame = |poll| MatchFrame {
        inputs: vec![(poll, vec![held(poll, ControllerPort::PORT_3)])],
        digests: vec![],
    };
    let log = party.room.at(0).lockstep().unwrap();
    for poll in [0, 2, 1, 4] {
        log.receive(MemberId(2), frame(poll));
    }
    let pad = |log: &Lockstep, poll| log.authority(ControllerPort::PORT_3, poll);
    assert_eq!(pad(log, 2), Some(held(2, ControllerPort::PORT_3)));
    assert_eq!((pad(log, 3), pad(log, 4)), (None, None));
    let (reported, next) = log.freeze(MemberId(2));
    assert_eq!((reported.len(), next), (3, 3));
    log.drop_member(MemberId(2), next, reported);
    assert_eq!(pad(log, 2), Some(held(2, ControllerPort::PORT_3)));
    assert_eq!(pad(log, 4), Some(ContInput::default()));
}
