//! One member's view of a running match: everyone's pads and state digests by
//! poll, merged into what its own runner needs next. A match that negotiated
//! speculation reads the same log one seat at a time, through [`SeatLog`].

use super::message::{
    pad_bytes, pad_from_bytes, HeldInput, Hex, MatchFrame, MatchPlan, MemberId, MessageError,
};
use super::speculation::SeatLog;
use fn64_runtime::{
    ContInput, ControllerPollOrdinal, ControllerPort, ControllerPortSet, InputBundle,
    NetplaySessionId, SimulationStateDigest,
};
use std::collections::BTreeMap;

struct Player {
    ports: ControllerPortSet,
    inputs: BTreeMap<u64, Vec<ContInput>>,
    /// First poll with no input yet.
    next_input: u64,
    /// Hold input that arrives ahead of a gap. Delayed lockstep ignores it:
    /// its transport keeps each sender's order.
    reorder: bool,
    digests: BTreeMap<u64, SimulationStateDigest>,
    frozen: bool,
    /// Idle from this poll on.
    dropped_from: Option<u64>,
}

impl Player {
    fn pads(&self, poll: u64) -> Option<Vec<ContInput>> {
        // A watcher has no ports, so nothing to wait for.
        if self.ports.is_empty() || self.dropped_from.is_some_and(|from| poll >= from) {
            return Some(vec![ContInput::default(); self.ports.len()]);
        }
        self.inputs.get(&poll).cloned()
    }

    fn accept(&mut self, poll: u64, pads: Vec<ContInput>) {
        let wanted = poll == self.next_input || (self.reorder && poll > self.next_input);
        if wanted && pads.len() == self.ports.len() {
            self.inputs.entry(poll).or_insert(pads);
            while self.inputs.contains_key(&self.next_input) {
                self.next_input += 1;
            }
        }
    }
}

/// How this member's state at one poll compares with the others'.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateReport {
    /// Everyone still playing reached this state.
    Agreed(SimulationStateDigest),
    Diverged {
        /// A digest that differs from this member's own.
        other: SimulationStateDigest,
        /// The one member that differs from all the others, if there is one.
        odd: Option<MemberId>,
    },
}

pub struct Lockstep {
    session: NetplaySessionId,
    me: MemberId,
    local: Player,
    remotes: BTreeMap<MemberId, Player>,
    remote_ports: ControllerPortSet,
    /// Inputs kept behind the compared poll, for a member that lagged when
    /// their sender was dropped.
    history: u64,
    next_remote_input: u64,
    next_report: u64,
    outbound: MatchFrame,
}

impl Lockstep {
    /// Admit a well-formed plan for one of its members, including watchers.
    pub fn new(plan: &MatchPlan, me: MemberId) -> Result<Self, MessageError> {
        Self::admit(plan, me, false)
    }

    /// The same match played with rollback, read through [`SeatLog`].
    pub fn speculative(plan: &MatchPlan, me: MemberId) -> Result<Self, MessageError> {
        Self::admit(plan, me, true)
    }

    fn admit(plan: &MatchPlan, me: MemberId, reorder: bool) -> Result<Self, MessageError> {
        // Local host proposals bypass wire decoding. Check uniqueness before
        // collecting into a map or port set, both of which collapse duplicates.
        if !plan.is_well_formed() {
            return Err(MessageError::Plan);
        }
        let mut remotes = plan
            .players
            .iter()
            .map(|player| {
                (
                    player.id,
                    Player {
                        ports: player.ports(),
                        inputs: BTreeMap::new(),
                        next_input: 0,
                        reorder,
                        digests: BTreeMap::new(),
                        frozen: false,
                        dropped_from: None,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        let local = remotes.remove(&me).ok_or(MessageError::Plan)?;
        let remote_ports = remotes.values().flat_map(|player| player.ports.iter());
        Ok(Self {
            session: NetplaySessionId::from_bytes(plan.id.0),
            me,
            remote_ports: ControllerPortSet::from_ports(remote_ports),
            local,
            remotes,
            history: 2 * u64::from(plan.capacity()),
            next_remote_input: 0,
            next_report: 0,
            outbound: MatchFrame::default(),
        })
    }

    pub fn remote_ports(&self) -> ControllerPortSet {
        self.remote_ports
    }

    /// Polls whose state every remaining player agreed on.
    pub fn compared_polls(&self) -> u64 {
        self.next_report
    }

    /// Next poll ordinal waiting for remote inputs.
    pub fn next_remote_poll(&self) -> u64 {
        self.next_remote_input
    }

    /// Remote seated members whose missing input is currently blocking
    /// `next_remote_input` while at least one active seated member has already
    /// supplied that poll.
    pub fn blocking_peers(&self) -> Vec<MemberId> {
        if self.remote_ports.is_empty() {
            return Vec::new();
        }
        let poll = self.next_remote_input;
        let someone_ahead = self.remotes.values().chain([&self.local]).any(|player| {
            !player.ports.is_empty() && player.dropped_from.is_none() && player.next_input > poll
        });
        if !someone_ahead {
            return Vec::new();
        }
        self.remotes
            .iter()
            .filter(|(_, player)| {
                !player.ports.is_empty()
                    && player.dropped_from.is_none()
                    && player.pads(poll).is_none()
            })
            .map(|(&id, _)| id)
            .collect()
    }

    fn player_mut(&mut self, id: MemberId) -> Option<&mut Player> {
        if id == self.me {
            Some(&mut self.local)
        } else {
            self.remotes.get_mut(&id)
        }
    }

    /// The local runner sampled its own ports.
    pub fn local_input(&mut self, bundle: InputBundle) {
        let poll = bundle.poll_ordinal().get();
        let pads: Vec<_> = bundle.inputs().map(|(_, pad)| pad).collect();
        self.local.accept(poll, pads.clone());
        self.outbound.inputs.push((poll, pads));
    }

    /// The local runner committed a poll.
    pub fn local_digest(&mut self, poll: u64, digest: SimulationStateDigest) {
        self.local.digests.insert(poll, digest);
        self.outbound.digests.push((poll, digest));
    }

    pub fn take_outbound(&mut self) -> Option<MatchFrame> {
        let frame = std::mem::take(&mut self.outbound);
        (!frame.is_empty()).then_some(frame)
    }

    /// Input and digests outside the window are ignored; only a faulty member
    /// sends them, and lockstep then waits for it as for a silent one.
    pub fn receive(&mut self, from: MemberId, frame: MatchFrame) {
        let limit = self.next_report + 4 * self.history;
        let digest_window = self.next_report..limit;
        let Some(player) = self.player_mut(from).filter(|player| !player.frozen) else {
            return;
        };
        for (poll, pads) in frame.inputs {
            if poll < limit {
                player.accept(poll, pads);
            }
        }
        for (poll, digest) in frame.digests {
            if digest_window.contains(&poll) {
                player.digests.entry(poll).or_insert(digest);
            }
        }
        self.follow_seats();
    }

    /// A speculating runner takes pads seat by seat, so no one reports merged
    /// bundles as sent. Stall attribution still needs the merged frontier.
    fn follow_seats(&mut self) {
        if !self.local.reorder {
            return;
        }
        let players = self.remotes.values().chain([&self.local]);
        let end = players.map(|player| player.next_input).max().unwrap_or(0);
        while self.next_remote_input < end && self.remote_input().is_some() {
            self.remote_input_sent();
        }
    }

    /// The next poll's pads for every port the local runner does not own, once
    /// all of them are known. Call [`Self::remote_input_sent`] after use.
    pub fn remote_input(&self) -> Option<InputBundle> {
        if self.remote_ports.is_empty() {
            return None;
        }
        let poll = self.next_remote_input;
        let mut pads: Vec<(ControllerPort, ContInput)> = Vec::new();
        for player in self.remotes.values() {
            pads.extend(player.ports.iter().zip(player.pads(poll)?));
        }
        let bundle = InputBundle::try_new(self.session, ControllerPollOrdinal::new(poll), pads);
        Some(bundle.expect("admitted remote ports are nonempty and disjoint"))
    }

    pub fn remote_input_sent(&mut self) {
        self.next_remote_input += 1;
    }

    /// Compare the next poll once everyone still playing has reported it.
    pub fn state_report(&self) -> Option<(u64, StateReport)> {
        let poll = self.next_report;
        let mine = *self.local.digests.get(&poll)?;
        let mut reports = vec![(self.me, mine)];
        for (&id, player) in &self.remotes {
            if player.dropped_from.is_none() {
                reports.push((id, *player.digests.get(&poll)?));
            }
        }
        let report = match reports.iter().find(|(_, digest)| *digest != mine) {
            None => StateReport::Agreed(mine),
            Some(&(_, other)) => StateReport::Diverged {
                other,
                odd: odd_one_out(&reports),
            },
        };
        Some((poll, report))
    }

    pub fn state_reported(&mut self) {
        self.next_report += 1;
        let keep_digests = self.next_report;
        let keep_inputs = self.next_report.saturating_sub(self.history);
        for player in self.remotes.values_mut().chain([&mut self.local]) {
            player.digests = player.digests.split_off(&keep_digests);
            player.inputs = player.inputs.split_off(&keep_inputs);
        }
    }

    /// Stop taking input from `member` and return everything held from it,
    /// with the first poll not held.
    pub fn freeze(&mut self, member: MemberId) -> (Vec<HeldInput>, u64) {
        let Some(player) = self.player_mut(member) else {
            return (Vec::new(), 0);
        };
        player.frozen = true;
        let held = player
            .inputs
            // No one has used input past a gap, so no one needs to keep it.
            .range(..player.next_input)
            .map(|(&poll, pads)| HeldInput {
                poll,
                pads: pads.iter().map(|pad| Hex(pad_bytes(*pad))).collect(),
            })
            .collect();
        (held, player.next_input)
    }

    /// Make `member` idle from `effective`, after filling in its input before
    /// that. Every member applies the same drop, so all runners see one input
    /// sequence.
    pub fn drop_member(&mut self, member: MemberId, effective: u64, held: Vec<HeldInput>) {
        let Some(player) = self.player_mut(member) else {
            return;
        };
        for input in held {
            if input.poll < effective {
                let pads = input.pads.iter().map(|pad| pad_from_bytes(pad.0)).collect();
                player.accept(input.poll, pads);
            }
        }
        player.frozen = true;
        player.dropped_from = Some(effective);
        self.follow_seats();
    }
}

impl SeatLog for Lockstep {
    fn authority(&self, port: ControllerPort, poll: u64) -> Option<ContInput> {
        let mut players = self.remotes.values().chain([&self.local]);
        let player = players.find(|player| player.ports.contains(port))?;
        // Input past a gap stays hidden. Exact interleaving closed here: this
        // member plays such an input -> its sender is dropped before the gap
        // fills -> everyone else plays that seat idle from the gap on.
        let dropped = player.dropped_from.is_some_and(|from| poll >= from);
        if !dropped && poll >= player.next_input {
            return None;
        }
        let seat = player.ports.iter().position(|own| own == port)?;
        Some(player.pads(poll)?[seat])
    }

    fn local_input(&mut self, poll: u64, pads: Vec<ContInput>) {
        self.local.accept(poll, pads.clone());
        self.outbound.inputs.push((poll, pads));
        self.follow_seats();
    }

    fn local_digest(&mut self, poll: u64, digest: SimulationStateDigest) {
        Self::local_digest(self, poll, digest);
    }
}

/// With three or more reports, the one that differs when all others agree.
fn odd_one_out(reports: &[(MemberId, SimulationStateDigest)]) -> Option<MemberId> {
    if reports.len() < 3 {
        return None;
    }
    reports.iter().map(|&(id, _)| id).find(|&id| {
        let mut others = reports.iter().filter(|(other, _)| *other != id);
        let first = others.next().map(|(_, digest)| digest);
        others.all(|(_, digest)| Some(digest) == first)
    })
}

#[cfg(test)]
mod tests {
    use super::super::message::{MatchPlayer, Seat};
    use super::*;

    fn plan() -> MatchPlan {
        // Member 3 watches.
        MatchPlan {
            id: Hex([7; 16]),
            rom_sha256: Hex([0; 32]),
            players: [(0, 1), (1, 2), (2, 3), (3, 0)]
                .map(|(id, seat)| MatchPlayer {
                    id: MemberId(id),
                    seat: Seat::from_number(seat),
                })
                .into(),
            delay: 2,
            saves: vec![],
            cold_aot: None,
        }
    }

    fn pad(button: u16) -> ContInput {
        ContInput {
            button,
            ..ContInput::default()
        }
    }

    fn input(poll: u64, button: u16) -> MatchFrame {
        MatchFrame {
            inputs: vec![(poll, vec![pad(button)])],
            digests: vec![],
        }
    }

    fn digest(poll: u64, fill: u8) -> MatchFrame {
        MatchFrame {
            inputs: vec![],
            digests: vec![(poll, SimulationStateDigest::from_bytes([fill; 32]))],
        }
    }

    fn buttons(lockstep: &Lockstep) -> Option<Vec<u16>> {
        let bundle = lockstep.remote_input()?;
        Some(bundle.inputs().map(|(_, pad)| pad.button).collect())
    }

    #[test]
    fn admission_rejects_absent_or_repeated_members() {
        let mut plan = plan();
        assert!(matches!(
            Lockstep::new(&plan, MemberId(4)),
            Err(MessageError::Plan)
        ));
        plan.players[3].id = MemberId(0);
        assert!(matches!(
            Lockstep::new(&plan, MemberId(0)),
            Err(MessageError::Plan)
        ));
    }

    #[test]
    fn admission_rejects_duplicate_local_and_remote_ports() {
        for seat in [1, 2] {
            let mut plan = plan();
            plan.players[2].seat = Seat::from_number(seat);
            assert!(matches!(
                Lockstep::new(&plan, MemberId(0)),
                Err(MessageError::Plan)
            ));
        }
    }

    #[test]
    fn admission_keeps_a_local_watcher_and_all_remote_seats() {
        let mut lockstep = Lockstep::new(&plan(), MemberId(3)).unwrap();
        assert_eq!(lockstep.remote_ports().bits(), 0b0111);
        let same = SimulationStateDigest::from_bytes([5; 32]);
        lockstep.local_digest(0, same);
        for member in 0..3 {
            lockstep.receive(MemberId(member), input(0, u16::from(member)));
            lockstep.receive(MemberId(member), digest(0, 5));
        }
        assert_eq!(buttons(&lockstep), Some(vec![0, 1, 2]));
        assert_eq!(
            lockstep.state_report(),
            Some((0, StateReport::Agreed(same)))
        );
    }

    #[test]
    fn remote_input_waits_for_every_seat_but_not_for_watchers() {
        let mut lockstep = Lockstep::new(&plan(), MemberId(0)).unwrap();
        assert_eq!(lockstep.remote_ports().bits(), 0b0110);
        lockstep.receive(MemberId(2), input(0, 30));
        assert_eq!(buttons(&lockstep), None);
        lockstep.receive(MemberId(1), input(0, 20));
        assert_eq!(buttons(&lockstep), Some(vec![20, 30]));
        lockstep.remote_input_sent();
        // Wrong pad count, repeat, and gap are all ignored.
        lockstep.receive(MemberId(3), input(1, 40));
        lockstep.receive(MemberId(1), input(0, 99));
        lockstep.receive(MemberId(1), input(2, 99));
        assert_eq!(buttons(&lockstep), None);
    }

    #[test]
    fn a_dropped_seat_replays_the_same_input_on_members_that_lagged() {
        let [mut ahead, mut behind] =
            [0, 1].map(|me| Lockstep::new(&plan(), MemberId(me)).unwrap());
        for poll in 0..3 {
            ahead.receive(MemberId(2), input(poll, 30 + poll as u16));
            ahead.receive(MemberId(1), input(poll, 1));
        }
        for poll in 0..5 {
            behind.receive(MemberId(0), input(poll, 1));
        }
        behind.receive(MemberId(2), input(0, 30));
        let (held, next) = ahead.freeze(MemberId(2));
        assert_eq!((held.len(), next), (3, 3));
        assert_eq!(behind.freeze(MemberId(2)).1, 1);
        // Frozen: this late frame reached only one member.
        behind.receive(MemberId(2), input(1, 77));
        for lockstep in [&mut ahead, &mut behind] {
            lockstep.drop_member(MemberId(2), next, held.clone());
        }
        ahead.receive(MemberId(1), input(3, 1));
        for lockstep in [&mut ahead, &mut behind] {
            let seen: Vec<u16> = (0..4)
                .map(|_| {
                    let pads = buttons(lockstep).unwrap();
                    lockstep.remote_input_sent();
                    pads[1]
                })
                .collect();
            assert_eq!(seen, [30, 31, 32, 0]);
        }
    }

    #[test]
    fn states_compare_across_everyone_still_playing() {
        let mut lockstep = Lockstep::new(&plan(), MemberId(0)).unwrap();
        let same = SimulationStateDigest::from_bytes([5; 32]);
        lockstep.local_digest(0, same);
        for member in [1, 2] {
            lockstep.receive(MemberId(member), digest(0, 5));
        }
        assert_eq!(lockstep.state_report(), None);
        lockstep.receive(MemberId(3), digest(0, 5));
        assert_eq!(
            lockstep.state_report(),
            Some((0, StateReport::Agreed(same)))
        );
        lockstep.state_reported();

        lockstep.local_digest(1, same);
        for (member, fill) in [(1, 5), (2, 6), (3, 5)] {
            lockstep.receive(MemberId(member), digest(1, fill));
        }
        assert_eq!(
            lockstep.state_report(),
            Some((
                1,
                StateReport::Diverged {
                    other: SimulationStateDigest::from_bytes([6; 32]),
                    odd: Some(MemberId(2)),
                }
            ))
        );
        // Once dropped, that member no longer counts.
        lockstep.drop_member(MemberId(2), 0, vec![]);
        assert_eq!(
            lockstep.state_report(),
            Some((1, StateReport::Agreed(same)))
        );
    }

    #[test]
    fn blocking_peers_attributes_only_stalled_seated_peers() {
        let mut lockstep = Lockstep::new(&plan(), MemberId(0)).unwrap();
        // Nobody has produced poll 0 yet: no stall attribution.
        assert_eq!(lockstep.blocking_peers(), Vec::<MemberId>::new());

        // Host produces poll 0, Guest 1 produces poll 0, Guest 2 has NOT.
        let session = NetplaySessionId::from_bytes([7; 16]);
        let own = InputBundle::try_new(
            session,
            ControllerPollOrdinal::new(0),
            [(ControllerPort::PORT_1, pad(1))],
        )
        .unwrap();
        lockstep.local_input(own);
        lockstep.receive(MemberId(1), input(0, 2));
        // Member 3 is a watcher (no ports) so only Member 2 is blocking.
        assert_eq!(lockstep.blocking_peers(), vec![MemberId(2)]);
        assert_eq!(lockstep.next_remote_poll(), 0);

        // Once Member 2 supplies poll 0, nobody is blocking.
        lockstep.receive(MemberId(2), input(0, 3));
        assert_eq!(lockstep.blocking_peers(), Vec::<MemberId>::new());
        assert!(lockstep.remote_input().is_some());
        lockstep.remote_input_sent();

        // Advance poll 1: Host supplies poll 1, both Guest 1 and Guest 2 stall -> both named.
        let own1 = InputBundle::try_new(
            session,
            ControllerPollOrdinal::new(1),
            [(ControllerPort::PORT_1, pad(1))],
        )
        .unwrap();
        lockstep.local_input(own1);
        assert_eq!(lockstep.blocking_peers(), vec![MemberId(1), MemberId(2)]);

        // Dropping Member 2 removes it from blocking attribution.
        lockstep.drop_member(MemberId(2), 1, vec![]);
        assert_eq!(lockstep.blocking_peers(), vec![MemberId(1)]);
    }
}
