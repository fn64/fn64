//! Room rules, without I/O: one instance per member's app.
//!
//! The host is authoritative. Guests ask; the host answers with a full
//! [`Roster`] or a match message, and applies its own messages to itself
//! through the same path guests use.

use super::lockstep::Lockstep;
use super::message::{
    BootSave, ChatText, ControlMessage, GameRef, GoneReason, HeldInput, Hex, MatchId, MatchPlan,
    MatchPlayer, Member, MemberId, MemberName, ROOM_PROTOCOL_VERSION, RomStatus, RoomMessage,
    Roster, Seat, StartBlock, decode_offer,
};
use super::speculation::{
    MAX_SPECULATIVE_FIELDS, ROLLBACK_CAPABILITY_VERSION, agreed_delay, negotiate,
};
use super::view::{
    ChatEntry, LinkStats, MatchOutcome, MatchPhase, MemberView, RoomStatus, RoomView,
    StallAttribution,
};
use super::voice::VoiceCommand;
use super::OnlineCheatsPolicy;
use crate::PeerId;
use crate::admission::{compare, validate_offer};
use fn64_runtime::multiplayer::wire::{HandshakeConfig, NetplayPeer, WireDatagram};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

const CHAT_HISTORY: usize = 100;
const PING_INTERVAL: Duration = Duration::from_secs(1);
const MAX_PONGS_PER_SECOND: usize = 4;
const HELLO_GRACE: Duration = Duration::from_secs(10);
/// Faster lobby cadence until every link has enough samples for a median to
/// filter out a single cold-connection or transient jitter spike.
const WARMUP_PING_INTERVAL: Duration = Duration::from_millis(200);
const WARMUP_PING_SAMPLES: usize = 3;
/// Recent round trips that size the input delay.
const PING_SAMPLES: usize = 8;
/// Members ping every second, so one silent this long during a match is gone.
const SILENCE_LIMIT: Duration = Duration::from_secs(8);
/// Grace window before lockstep stall attribution / auto-pause surfaces on [`RoomView`].
pub const STALL_GRACE: Duration = Duration::from_millis(1_500);
/// Bounded timeout after which the host evicts a peer stalling the lockstep window.
pub const STALL_EVICT_LIMIT: Duration = Duration::from_secs(10);
const BOOT_LIMIT: Duration = Duration::from_secs(120);
const FIELD_MS: f64 = 1000.0 / 60.0;

/// What a player can ask of the room, from the app or its runner's drawer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoomCommand {
    SetName(MemberName),
    Chat(ChatText),
    /// Take a free seat, or watch.
    RequestSeat(Option<Seat>),
    /// Toggle this seated player's lobby readiness (Room Protocol v5).
    SetReady(bool),
    /// Host: put a member in a seat, swapping with whoever holds it.
    AssignSeat {
        member: MemberId,
        seat: Option<Seat>,
    },
    /// Host: mute or unmute a guest's room chat messages.
    SetPeerChatMuted {
        member: MemberId,
        muted: bool,
    },
    /// Host: evict a guest from the room (`kicked_by_host`, rejoin allowed).
    KickPeer {
        member: MemberId,
    },
    /// Host: evict and room-ban a guest (`banned_from_room`, rejected with 403 until room closes).
    BanPeer {
        member: MemberId,
    },
    SelectGame(GameRef),
    SetCheats {
        rom: Hex<32>,
        policy: OnlineCheatsPolicy,
    },
    ConfirmPolicy(Hex<32>),
    /// Host: let later matches predict up to this many fields, if every player
    /// supports it. Zero, the default, plays delayed lockstep.
    SetRollback {
        max_speculative_fields: u8,
    },
    StartMatch,
    EndMatch,
    LeaveRoom,
    Voice(VoiceCommand),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// To everyone else in the room. Control only: the relay knows of
    /// newcomers before this app does, so a broadcast can reach a member who
    /// does not have the game.
    Announce(ControlMessage),
    Send {
        to: MemberId,
        message: RoomMessage,
    },
    /// Host: ask the relay to kick `member` and rotate room encryption keys.
    KickPeer {
        member: MemberId,
    },
    /// Host: ask the relay to ban `member` and rotate room encryption keys.
    BanPeer {
        member: MemberId,
    },
    /// Host: read the save files and call [`RoomService::propose_match`].
    ReadSaves,
    LaunchRunner {
        plan: MatchPlan,
        saves: Vec<BootSave>,
    },
    /// Everyone matches: let the runner finish its handshake and play.
    StartRunner,
    StopRunner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerExit {
    Closed,
    Crashed,
}

struct ActiveMatch {
    plan: MatchPlan,
    max_speculative_fields: u8,
    /// Present while this member's own runner takes part.
    lockstep: Option<Lockstep>,
    saves: Vec<BootSave>,
    launched: bool,
    started: bool,
    since: Instant,
    playing: BTreeSet<MemberId>,
    /// Host: handshake offers received so far.
    offers: BTreeMap<MemberId, HandshakeConfig>,
    /// Host: members being dropped, and what each survivor holds from them.
    drops: BTreeMap<MemberId, BTreeMap<MemberId, (Vec<HeldInput>, u64)>>,
    /// Members currently stalling lockstep, and when their current stall began.
    stall_since: BTreeMap<MemberId, Instant>,
    /// Poll ordinal currently blocked by stalled members.
    stall_poll: Option<u64>,
}

#[derive(Default)]
pub(super) struct SendWindow(VecDeque<Instant>);

impl SendWindow {
    pub(super) fn count(&mut self, now: Instant) -> usize {
        while self
            .0
            .front()
            .is_some_and(|&at| now.duration_since(at) >= Duration::from_secs(1))
        {
            self.0.pop_front();
        }
        self.0.len()
    }

    pub(super) fn record(&mut self, now: Instant) {
        self.count(now);
        self.0.push_back(now);
    }

    pub(super) fn try_admit(&mut self, now: Instant, limit: usize) -> bool {
        if self.count(now) >= limit {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

struct Link {
    reviewing: bool,
    confirmed: Option<Hex<32>>,
    joined_at: Instant,
    last_heard: Instant,
    recent_ms: VecDeque<u32>,
    pongs: SendWindow,
    /// Host: fields this member offered to predict, in this version.
    rollback: u8,
}

impl Link {
    /// Median of recent RTT samples, so a single outlier spike neither
    /// flickers the display nor inflates initial lockstep delay. With two
    /// samples, choose the lower one: network RTT outliers are positive
    /// queueing/warmup spikes, never below the physical path.
    fn typical(&self) -> Option<u32> {
        let len = self.recent_ms.len();
        if len == 0 {
            return None;
        }
        let mut sorted: Vec<u32> = self.recent_ms.iter().copied().collect();
        sorted.sort_unstable();
        if len == 2 {
            Some(sorted[0])
        } else {
            let lo = sorted[(len - 1) / 2];
            let hi = sorted[len / 2];
            Some(lo + (hi - lo) / 2)
        }
    }

    fn warmed_typical(&self) -> Option<u32> {
        (self.recent_ms.len() >= WARMUP_PING_SAMPLES)
            .then(|| self.typical())
            .flatten()
    }
}

pub struct RoomService {
    me: MemberId,
    name: MemberName,
    code: String,
    invite: String,
    status: RoomStatus,
    roster: Roster,
    confirmed: Option<Hex<32>>,
    peers: BTreeMap<MemberId, Link>,
    /// Host: the slowest round trip each member reported.
    reported_ms: BTreeMap<MemberId, u32>,
    /// Fields this app's runner can predict. Zero until the app says so.
    rollback_support: u8,
    /// Host: the room's opt-in.
    rollback_wanted: u8,
    /// Guest: the host asked, so a later change of support is news to it.
    rollback_probed: bool,
    chat: VecDeque<ChatEntry>,
    active: Option<ActiveMatch>,
    outcome: Option<MatchOutcome>,
    started_at: Instant,
    last_tick: Instant,
    next_ping: Instant,
    out: Vec<Output>,
}

impl RoomService {
    pub fn new(
        me: MemberId,
        name: Option<MemberName>,
        code: String,
        invite: String,
        now: Instant,
    ) -> Self {
        Self::with_preflight(me, name, code, invite, now, false)
    }

    pub(super) fn with_preflight(
        me: MemberId,
        name: Option<MemberName>,
        code: String,
        invite: String,
        now: Instant,
        preview: bool,
    ) -> Self {
        let name = name.unwrap_or_else(|| {
            MemberName::new(&format!("Player {}", me.0 + 1)).expect("a printable name")
        });
        let mut service = Self {
            me,
            name: name.clone(),
            code,
            invite,
            status: RoomStatus::Open,
            roster: Roster::default(),
            confirmed: None,
            peers: BTreeMap::new(),
            reported_ms: BTreeMap::new(),
            rollback_support: 0,
            rollback_wanted: 0,
            rollback_probed: false,
            chat: VecDeque::new(),
            active: None,
            outcome: None,
            started_at: now,
            last_tick: now,
            next_ping: now,
            out: Vec::new(),
        };
        if service.is_host() {
            service.add_member(me, name);
        } else if preview {
            service.status = RoomStatus::Connecting;
            service.send_to_host(ControlMessage::Preview);
        } else {
            service.say_hello();
        }
        service
    }

    pub fn is_host(&self) -> bool {
        self.me == MemberId::HOST
    }

    pub fn me(&self) -> MemberId {
        self.me
    }

    pub fn is_closed(&self) -> bool {
        matches!(self.status, RoomStatus::Closed(_))
    }

    pub fn roster(&self) -> &Roster {
        &self.roster
    }

    pub fn take_outputs(&mut self) -> Vec<Output> {
        std::mem::take(&mut self.out)
    }

    /// The match this member's runner takes part in.
    pub fn lockstep(&mut self) -> Option<&mut Lockstep> {
        self.active.as_mut()?.lockstep.as_mut()
    }

    /// Fields the current match may predict. Zero is delayed lockstep.
    pub fn speculative_fields(&self) -> u8 {
        self.active
            .as_ref()
            .map_or(0, |active| active.max_speculative_fields)
    }

    /// Say how far this app's runner can predict and rewind. Rooms play
    /// delayed lockstep unless the host opts in and every player says so.
    pub fn set_rollback_support(&mut self, max_speculative_fields: u8) {
        self.rollback_support = max_speculative_fields.min(MAX_SPECULATIVE_FIELDS);
        if self.rollback_probed {
            self.report_rollback_support();
        }
    }

    fn report_rollback_support(&mut self) {
        self.send_to_host(ControlMessage::RollbackSupport {
            version: ROLLBACK_CAPABILITY_VERSION,
            max_speculative_fields: self.rollback_support,
        });
    }

    /// Host: ask a newcomer, unless this room plays delayed lockstep anyway.
    fn probe_rollback(&mut self, member: MemberId) {
        if self.rollback_wanted != 0 && member != self.me {
            let version = ROLLBACK_CAPABILITY_VERSION;
            self.send(member, ControlMessage::RollbackProbe { version });
        }
    }

    fn negotiated_rollback(&self, players: &[MatchPlayer]) -> u8 {
        let support = players.iter().map(|player| match player.id == self.me {
            true => self.rollback_support,
            false => self.peers.get(&player.id).map_or(0, |link| link.rollback),
        });
        negotiate(self.rollback_wanted, support)
    }

    /// Queue everything the runner produced since the last call.
    pub fn flush_match_frame(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        let Some(frame) = active.lockstep.as_mut().and_then(Lockstep::take_outbound) else {
            return;
        };
        let id = active.plan.id;
        let others = active.playing.iter().copied().filter(|&id| id != self.me);
        let message = RoomMessage::Frame { id, frame };
        self.out.extend(others.map(|to| Output::Send {
            to,
            message: message.clone(),
        }));
    }

    /// Relay messages that one match frame costs.
    pub fn match_frame_copies(&self) -> usize {
        self.active
            .as_ref()
            .map_or(1, |active| active.playing.len().saturating_sub(1).max(1))
    }

    fn send(&mut self, to: MemberId, message: ControlMessage) {
        self.out.push(Output::Send {
            to,
            message: RoomMessage::Control(message),
        });
    }

    fn review_policy(&self) -> Option<Hex<32>> {
        if self.is_host() || self.roster.members.is_empty() {
            return None;
        }
        let binding = self.roster.policy_binding();
        (self.roster.member(self.me).is_none()
            || (self.roster.cheats.synced().is_some() && self.confirmed != Some(binding)))
        .then_some(binding)
    }

    fn say_hello(&mut self) {
        let hello = ControlMessage::Hello {
            protocol: ROOM_PROTOCOL_VERSION,
            name: self.name.clone(),
        };
        self.send_to_host(hello);
    }

    fn send_to_host(&mut self, message: ControlMessage) {
        if self.is_host() {
            self.on_request(self.me, message);
        } else {
            self.send(MemberId::HOST, message);
        }
    }

    /// Host: tell everyone, this app included.
    fn announce(&mut self, message: ControlMessage, now: Instant) {
        debug_assert!(self.is_host());
        self.out.push(Output::Announce(message.clone()));
        self.on_announcement(message, now);
    }

    fn publish_roster(&mut self) {
        self.roster.playing = self.active.is_some();
        let roster = self.roster.clone();
        let message = ControlMessage::Roster { roster };
        self.out.push(Output::Announce(message));
    }

    pub fn note(&mut self, text: impl Into<String>) {
        self.push_chat(None, None, text.into());
    }

    fn push_chat(&mut self, author: Option<String>, seat: Option<Seat>, text: String) {
        if self.chat.len() == CHAT_HISTORY {
            self.chat.pop_front();
        }
        self.chat.push_back(ChatEntry {
            author,
            text,
            seat,
            received_at_unix_secs: now_unix_secs(),
        });
    }

    fn name_of(&self, id: MemberId) -> String {
        self.roster.member(id).map_or_else(
            || format!("Player {}", id.0 + 1),
            |member| member.name.as_str().to_owned(),
        )
    }

    // --- Membership -------------------------------------------------------

    pub fn peer_joined(&mut self, id: MemberId, now: Instant) {
        self.peers.entry(id).or_insert_with(|| Link {
            reviewing: false,
            confirmed: None,
            joined_at: now,
            last_heard: now,
            recent_ms: VecDeque::new(),
            pongs: SendWindow::default(),
            rollback: 0,
        });
        if self.active.is_none() {
            self.next_ping = self.next_ping.min(now + WARMUP_PING_INTERVAL);
        }
    }

    pub fn peer_left(&mut self, id: MemberId, now: Instant) {
        self.peers.remove(&id);
        self.reported_ms.remove(&id);
        if id == MemberId::HOST {
            self.close("The host left the room.");
            return;
        }
        if self.roster.member(id).is_none() {
            return;
        }
        let name = self.name_of(id);
        self.note(format!("{name} left."));
        if self.is_host() {
            self.member_gone(id, GoneReason::LeftRoom, now);
            self.roster.members.retain(|member| member.id != id);
            self.publish_roster();
        }
    }

    pub fn close(&mut self, reason: &str) {
        if !self.is_closed() {
            self.status = RoomStatus::Closed(reason.to_owned());
            self.finish_match(None);
        }
    }

    /// Host: seat a newcomer at the lowest free port.
    fn add_member(&mut self, id: MemberId, name: MemberName) {
        let seat = Seat::ALL
            .into_iter()
            .find(|&seat| self.roster.seated(seat).is_none());
        self.roster.members.push(Member {
            id,
            name,
            seat,
            rom: RomStatus::Checking,
            cold_aot: None,
            chat_muted: false,
            ready: false,
        });
        self.roster.members.sort_by_key(|member| member.id);
    }

    /// Seats are fixed once a match is proposed: each runner's handshake names
    /// the ports it samples.
    fn seats_locked(&self) -> bool {
        self.active.is_some()
    }

    fn assign_seat(&mut self, id: MemberId, seat: Option<Seat>) {
        if self.seats_locked() {
            return;
        }
        let Some(from) = self.roster.member(id).map(|member| member.seat) else {
            return;
        };
        if from == seat {
            return;
        }
        if let Some(holder) = seat.and_then(|seat| self.roster.seated(seat)).map(|m| m.id) {
            let holder_member = self.roster.member_mut(holder).expect("just found");
            holder_member.seat = from;
            holder_member.ready = false;
        }
        let member = self.roster.member_mut(id).expect("just found");
        member.seat = seat;
        member.ready = false;
        self.publish_roster();
    }

    // --- Commands ---------------------------------------------------------

    pub fn command(&mut self, command: RoomCommand, now: Instant) {
        self.last_tick = now;
        if self.is_closed() {
            return;
        }
        match command {
            RoomCommand::SetName(name) => {
                self.name = name;
                if self.roster.member(self.me).is_some() {
                    self.say_hello();
                }
            }
            RoomCommand::Chat(text) => {
                if self
                    .roster
                    .member(self.me)
                    .is_some_and(|member| member.chat_muted)
                {
                    self.note("Your chat is muted by the host.");
                    return;
                }
                let seat = self.roster.member(self.me).and_then(|member| member.seat);
                self.push_chat(
                    Some(self.name.as_str().to_owned()),
                    seat,
                    text.as_str().to_owned(),
                );
                self.out
                    .push(Output::Announce(ControlMessage::Chat { text }));
            }
            RoomCommand::RequestSeat(seat) => {
                self.send_to_host(ControlMessage::RequestSeat { seat });
            }
            RoomCommand::SetReady(ready) => {
                self.send_to_host(ControlMessage::SetReady { ready });
            }
            RoomCommand::AssignSeat { member, seat } if self.is_host() => {
                self.assign_seat(member, seat);
            }
            RoomCommand::SetPeerChatMuted { member, muted }
                if self.is_host() && member != MemberId::HOST =>
            {
                if let Some(target) = self.roster.member_mut(member) {
                    if target.chat_muted != muted {
                        target.chat_muted = muted;
                        let name = target.name.as_str().to_owned();
                        self.note(if muted {
                            format!("{name}'s chat was muted by the host.")
                        } else {
                            format!("{name}'s chat was unmuted by the host.")
                        });
                        self.publish_roster();
                    }
                }
            }
            RoomCommand::KickPeer { member } if self.is_host() && member != MemberId::HOST => {
                self.moderate_remove(member, false, now);
            }
            RoomCommand::BanPeer { member } if self.is_host() && member != MemberId::HOST => {
                self.moderate_remove(member, true, now);
            }
            RoomCommand::SelectGame(game) if self.is_host() && self.active.is_none() => {
                self.outcome = None;
                self.roster.game = Some(game);
                self.roster.cheats = OnlineCheatsPolicy::Disallowed;
                self.roster.policy_revision += 1;
                for member in &mut self.roster.members {
                    member.rom = RomStatus::Checking;
                    member.cold_aot = None;
                    member.ready = false;
                }
                self.publish_roster();
            }
            RoomCommand::SetCheats { rom, policy }
                if self.is_host()
                    && self.active.is_none()
                    && self
                        .roster
                        .game
                        .as_ref()
                        .is_some_and(|game| game.rom_sha256 == rom)
                    && self.roster.cheats != policy =>
            {
                self.roster.cheats = policy;
                self.roster.policy_revision += 1;
                for member in &mut self.roster.members {
                    member.ready = false;
                }
                self.outcome = None;
                self.publish_roster();
            }
            RoomCommand::ConfirmPolicy(binding) if self.review_policy() == Some(binding) => {
                self.confirmed = Some(binding);
                self.send_to_host(ControlMessage::ConfirmPolicy {
                    name: self.name.clone(),
                    binding,
                });
            }
            RoomCommand::SetRollback {
                max_speculative_fields,
            } if self.is_host()
                && self.active.is_none()
                && max_speculative_fields <= MAX_SPECULATIVE_FIELDS =>
            {
                let asked = std::mem::replace(&mut self.rollback_wanted, max_speculative_fields);
                if asked == 0 && max_speculative_fields != 0 {
                    let members: Vec<_> = self.roster.members.iter().map(|m| m.id).collect();
                    for member in members {
                        self.probe_rollback(member);
                    }
                }
            }
            RoomCommand::StartMatch => match self.start_block() {
                None => self.out.push(Output::ReadSaves),
                Some(block) => self.outcome = Some(MatchOutcome::Refused(block)),
            },
            RoomCommand::EndMatch => {
                if let Some(id) = self.active.as_ref().map(|active| active.plan.id) {
                    if self.is_host() {
                        self.announce(ControlMessage::MatchEnd { id }, now);
                    } else {
                        // A guest only takes itself out of the match.
                        self.out.push(Output::StopRunner);
                        self.runner_exited(RunnerExit::Closed, now);
                    }
                }
            }
            RoomCommand::LeaveRoom => self.close("You left the room."),
            RoomCommand::Voice(_) => {}
            RoomCommand::AssignSeat { .. }
            | RoomCommand::SetPeerChatMuted { .. }
            | RoomCommand::KickPeer { .. }
            | RoomCommand::BanPeer { .. }
            | RoomCommand::SetCheats { .. }
            | RoomCommand::ConfirmPolicy(_)
            | RoomCommand::SetRollback { .. }
            | RoomCommand::SelectGame(_) => {}
        }
    }

    fn moderate_remove(&mut self, member: MemberId, ban: bool, now: Instant) {
        if self.roster.member(member).is_none() && !self.peers.contains_key(&member) {
            return;
        }
        let name = self.name_of(member);
        // Emit relay moderation BEFORE any subsequent announcements so the
        // supervisor enforces the relay kick/ban and rotates the room key
        // prior to broadcasting SeatFreeze / Roster to remaining peers.
        self.out.push(if ban {
            Output::BanPeer { member }
        } else {
            Output::KickPeer { member }
        });
        self.note(if ban {
            format!("{name} was banned from the room.")
        } else {
            format!("{name} was kicked by the host.")
        });
        self.peers.remove(&member);
        self.reported_ms.remove(&member);
        self.member_gone(member, GoneReason::Kicked, now);
        self.roster.members.retain(|m| m.id != member);
        self.publish_roster();
    }

    /// This app finished looking for the room's game (Dynamic lane).
    pub fn set_rom_status(&mut self, rom_sha256: Hex<32>, status: RomStatus) {
        self.set_rom_status_with_cold_aot(rom_sha256, status, None);
    }

    /// This app finished looking for the room's game and optionally advertises
    /// a clean host-independent cold Static AOT build key for negotiation.
    pub fn set_rom_status_with_cold_aot(
        &mut self,
        rom_sha256: Hex<32>,
        status: RomStatus,
        cold_aot: Option<Hex<32>>,
    ) {
        let cold_aot = (status == RomStatus::HasGame).then_some(cold_aot).flatten();
        self.send_to_host(ControlMessage::RomStatus {
            rom_sha256,
            status,
            cold_aot,
        });
    }

    /// What stops the host from starting a match now.
    pub fn start_block(&self) -> Option<StartBlock> {
        if !self.is_host() {
            return Some(StartBlock::NotHost);
        }
        if self.active.is_some() {
            return Some(StartBlock::MatchRunning);
        }
        if self.roster.game.is_none() {
            return Some(StartBlock::NoGame);
        }
        // Members watching without the game just stay in the room and chat.
        let needed = |member: &&Member| member.seat.is_some() || member.id == self.me;
        for member in self.roster.members.iter().filter(needed) {
            let member_id = member.id;
            match member.rom {
                RomStatus::HasGame => {}
                RomStatus::Checking => return Some(StartBlock::CheckingGame { member: member_id }),
                RomStatus::MissingGame => {
                    return Some(StartBlock::MissingGame { member: member_id });
                }
                RomStatus::DifferentVersion => {
                    return Some(StartBlock::DifferentVersion { member: member_id });
                }
            }
        }
        let players = self.planned_players();
        if self.roster.cheats.synced().is_some() {
            let binding = self.roster.policy_binding();
            for player in &players {
                if player.id != self.me
                    && self.peers.get(&player.id).and_then(|peer| peer.confirmed) != Some(binding)
                {
                    return Some(StartBlock::ReviewingCheats { member: player.id });
                }
            }
        }
        let seated = players.iter().any(|player| player.seat.is_some());
        (players.len() < 2 || !seated).then_some(StartBlock::NeedPlayers)
    }

    fn planned_players(&self) -> Vec<MatchPlayer> {
        self.roster
            .members
            .iter()
            .filter(|member| member.rom == RomStatus::HasGame)
            .map(|member| MatchPlayer {
                id: member.id,
                seat: member.seat,
            })
            .collect()
    }

    fn negotiated_cold_aot(&self) -> Option<Hex<32>> {
        if self.roster.cheats.synced().is_some() {
            return None;
        }
        let mut keys = self
            .roster
            .members
            .iter()
            .filter(|member| member.rom == RomStatus::HasGame)
            .map(|member| member.cold_aot);
        let first = keys.next()??;
        keys.all(|key| key == Some(first)).then_some(first)
    }

    /// Host: answer [`Output::ReadSaves`].
    pub fn propose_match(&mut self, id: MatchId, saves: Vec<BootSave>, now: Instant) {
        if let Some(block) = self.start_block() {
            self.outcome = Some(MatchOutcome::Refused(block));
            return;
        }
        let game = self.roster.game.as_ref().expect("checked by start_block");
        let own = self.peers.values().filter_map(Link::typical);
        let worst = self.reported_ms.values().copied().chain(own).max();
        let players = self.planned_players();
        let max_speculative_fields = self.negotiated_rollback(&players);
        let plan = MatchPlan {
            id,
            rom_sha256: game.rom_sha256,
            players,
            delay: agreed_delay(delay_for(worst.unwrap_or(0)), max_speculative_fields),
            saves: saves.iter().map(BootSave::reference).collect(),
            cold_aot: self.negotiated_cold_aot(),
        };
        let players = plan.players.clone();
        let binding = self.roster.policy_binding();
        let propose = ControlMessage::MatchPropose {
            binding,
            plan,
            max_speculative_fields,
        };
        self.announce(propose, now);
        for save in saves {
            for player in players.iter().filter(|player| player.id != self.me) {
                self.out.push(Output::Send {
                    to: player.id,
                    message: RoomMessage::BootSave {
                        id,
                        save: save.clone(),
                    },
                });
            }
            self.receive_save(id, save);
        }
        self.publish_roster();
    }

    // --- Local runner -----------------------------------------------------

    /// The runner booted and offered `config`.
    pub fn runner_ready(&mut self, config: HandshakeConfig, now: Instant) {
        let Some(id) = self.active.as_ref().map(|active| active.plan.id) else {
            return;
        };
        let peer = NetplayPeer::Host;
        let offer = crate::hex(&WireDatagram::HandshakeOffer { peer, config }.encode());
        let binding = self.roster.policy_binding();
        self.send_to_host(ControlMessage::MatchReady { id, offer, binding });
        if self.is_host() {
            self.check_offers(now);
        }
    }

    /// The runner process ended while its match was still on.
    pub fn runner_exited(&mut self, exit: RunnerExit, now: Instant) {
        let Some(active) = &mut self.active else {
            return;
        };
        if active.lockstep.take().is_none() {
            return;
        }
        let reason = match exit {
            _ if !active.started => GoneReason::DidNotStart,
            RunnerExit::Closed => GoneReason::Closed,
            RunnerExit::Crashed => GoneReason::Crashed,
        };
        let gone = ControlMessage::RunnerGone {
            id: active.plan.id,
            reason,
        };
        self.out.push(Output::Announce(gone));
        self.on_runner_gone(self.me, reason, now);
    }

    /// This member's state differs from another's at `poll`.
    pub fn diverged(&mut self, poll: u64, odd: Option<MemberId>) {
        let Some(id) = self.active.as_ref().map(|active| active.plan.id) else {
            return;
        };
        self.out
            .push(Output::Announce(ControlMessage::Desync { id, poll, odd }));
        self.on_desync(poll, odd);
    }

    fn on_desync(&mut self, poll: u64, odd: Option<MemberId>) {
        let odd = odd.map(|id| self.name_of(id));
        self.finish_match(Some(MatchOutcome::Desync { poll, odd }));
        if self.is_host() {
            self.publish_roster();
        }
    }

    // --- Match progress ---------------------------------------------------

    fn finish_match(&mut self, outcome: Option<MatchOutcome>) {
        if self.active.take().is_some() {
            self.out.push(Output::StopRunner);
            for member in &mut self.roster.members {
                member.ready = false;
            }
        }
        if outcome.is_some() {
            self.outcome = outcome;
        }
    }

    fn on_runner_gone(&mut self, member: MemberId, reason: GoneReason, now: Instant) {
        let seat = self
            .active
            .as_ref()
            .and_then(|active| active.plan.player(member))
            .and_then(|player| player.seat);
        self.outcome = Some(MatchOutcome::RunnerGone {
            name: self.name_of(member),
            mine: member == self.me,
            seat,
            reason,
        });
        if self.is_host() {
            self.member_gone(member, reason, now);
        }
    }

    /// Host: `member` stopped playing. Drop its seat, or call off a match that
    /// had not started.
    fn member_gone(&mut self, member: MemberId, reason: GoneReason, now: Instant) {
        let Some(active) = &mut self.active else {
            return;
        };
        if !active.playing.contains(&member) {
            return;
        }
        let id = active.plan.id;
        if !active.started {
            let block = StartBlock::DidNotStart { member };
            self.announce(ControlMessage::MatchRefused { id, block }, now);
            self.publish_roster();
            return;
        }
        if matches!(
            reason,
            GoneReason::LeftRoom | GoneReason::Kicked | GoneReason::Stalled
        ) {
            let seat = active.plan.player(member).and_then(|player| player.seat);
            self.outcome = Some(MatchOutcome::RunnerGone {
                name: self.name_of(member),
                mine: false,
                seat,
                reason,
            });
        }
        // Exact interleaving closed here: the member's last input reached some
        // survivors and not others. Everyone first stops accepting its input,
        // then reports what it holds; only then does the host pick the poll
        // from which its ports are idle, and hands out the missing input.
        let active = self.active.as_mut().expect("still active");
        active.stall_since.remove(&member);
        active.drops.insert(member, BTreeMap::new());
        self.announce(ControlMessage::SeatFreeze { id, member }, now);
        self.settle_drops(now);
    }

    fn settle_drops(&mut self, now: Instant) {
        loop {
            let Some(active) = &mut self.active else {
                return;
            };
            let id = active.plan.id;
            if active.playing.is_empty() {
                self.announce(ControlMessage::MatchEnd { id }, now);
                self.publish_roster();
                return;
            }
            let playing = &active.playing;
            let settled = active
                .drops
                .iter()
                .find(|(_, reports)| playing.iter().all(|id| reports.contains_key(id)))
                .map(|(&member, _)| member);
            let Some(member) = settled else {
                return;
            };
            let reports = active.drops.remove(&member).expect("just found");
            let (held, effective) = reports
                .into_iter()
                .filter(|(id, _)| active.playing.contains(id))
                .map(|(_, report)| report)
                .max_by_key(|(_, next)| *next)
                .expect("someone is playing");
            let drop = ControlMessage::SeatDrop {
                id,
                member,
                effective,
                held,
            };
            self.announce(drop, now);
        }
    }

    fn receive_save(&mut self, id: MatchId, save: BootSave) {
        let Some(active) = self.active.as_mut().filter(|active| active.plan.id == id) else {
            return;
        };
        let expected = active.plan.saves.contains(&save.reference());
        if active.launched || !expected || active.saves.contains(&save) {
            return;
        }
        active.saves.push(save);
        self.launch_when_ready();
    }

    fn launch_when_ready(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        let complete = active.saves.len() == active.plan.saves.len();
        if complete && active.lockstep.is_some() && !std::mem::replace(&mut active.launched, true) {
            self.out.push(Output::LaunchRunner {
                plan: active.plan.clone(),
                saves: std::mem::take(&mut active.saves),
            });
        }
    }

    /// Host: compare every offer with this app's own, then start.
    fn check_offers(&mut self, now: Instant) {
        let Some(active) = &self.active else {
            return;
        };
        let Some(mine) = active.offers.get(&self.me) else {
            return;
        };
        let id = active.plan.id;
        let host = PeerId(usize::from(self.me.0));
        for (&member, offer) in &active.offers {
            let peer = PeerId(usize::from(member.0));
            let checked =
                validate_offer(peer, offer).and_then(|()| compare(host, mine, peer, offer));
            if let Err(mismatch) = checked {
                let block = StartBlock::Mismatch {
                    member,
                    field: mismatch.field,
                    expected: mismatch.expected,
                    found: mismatch.found,
                };
                self.announce(ControlMessage::MatchRefused { id, block }, now);
                self.publish_roster();
                return;
            }
        }
        if !active.started
            && active
                .playing
                .iter()
                .all(|id| active.offers.contains_key(id))
        {
            self.announce(ControlMessage::MatchStart { id }, now);
        }
    }

    // --- Messages ---------------------------------------------------------

    pub fn receive(&mut self, from: MemberId, message: RoomMessage, now: Instant) {
        self.last_tick = now;
        if self.is_closed() {
            return;
        }
        if let Some(link) = self.peers.get_mut(&from) {
            link.last_heard = now;
        }
        match message {
            RoomMessage::Frame { id, frame } => {
                if let Some(active) = self.active.as_mut().filter(|active| active.plan.id == id) {
                    if let Some(lockstep) = &mut active.lockstep {
                        lockstep.receive(from, frame);
                    }
                }
                self.update_stall_tracking(now);
            }
            RoomMessage::BootSave { id, save } if from == MemberId::HOST => {
                self.receive_save(id, save);
            }
            RoomMessage::BootSave { .. } | RoomMessage::Voice(_) => {}
            RoomMessage::Control(message) => self.receive_control(from, message, now),
        }
    }

    fn receive_control(&mut self, from: MemberId, message: ControlMessage, now: Instant) {
        let current = |id: &MatchId| {
            self.active
                .as_ref()
                .is_some_and(|active| active.plan.id == *id && active.playing.contains(&from))
        };
        match message {
            ControlMessage::Chat { text } => {
                let Some(member) = self.roster.member(from) else {
                    return;
                };
                if member.chat_muted {
                    return;
                }
                let seat = member.seat;
                let author = self.name_of(from);
                self.push_chat(Some(author), seat, text.into());
            }
            ControlMessage::Ping { sent_ms } => {
                if self.roster.member(from).is_some()
                    && self
                        .peers
                        .get_mut(&from)
                        .is_some_and(|link| link.pongs.try_admit(now, MAX_PONGS_PER_SECOND))
                {
                    self.send(from, ControlMessage::Pong { sent_ms });
                }
            }
            ControlMessage::Pong { sent_ms } => {
                if self.roster.member(from).is_none() {
                    return;
                }
                let rtt = self.clock_ms(now).saturating_sub(sent_ms);
                let mut settled_link = false;
                if let Some(link) = self.peers.get_mut(&from) {
                    if link.recent_ms.len() == PING_SAMPLES {
                        link.recent_ms.pop_front();
                    }
                    link.recent_ms.push_back(rtt.min(60_000) as u32);
                    settled_link =
                        self.active.is_none() && link.recent_ms.len() == WARMUP_PING_SAMPLES;
                }
                if settled_link {
                    if let Some(worst_ping_ms) = self.peers.values().filter_map(Link::typical).max()
                    {
                        self.send_to_host(ControlMessage::LinkReport { worst_ping_ms });
                    }
                }
            }
            ControlMessage::RunnerGone { id, reason } if current(&id) => {
                self.on_runner_gone(from, reason, now);
            }
            ControlMessage::Desync { id, poll, odd } if current(&id) => {
                self.on_desync(poll, odd);
            }
            ControlMessage::RunnerGone { .. } | ControlMessage::Desync { .. } => {}
            message if from == MemberId::HOST => self.on_announcement(message, now),
            message if self.is_host() => {
                self.on_request(from, message);
                self.check_offers(now);
                self.settle_drops(now);
            }
            // Only the host decides anything.
            _ => {}
        }
    }

    /// Host: a member asked for something or reported on itself.
    fn on_request(&mut self, from: MemberId, message: ControlMessage) {
        match message {
            ControlMessage::Hello { protocol, .. } if protocol != ROOM_PROTOCOL_VERSION => {
                let protocol = ROOM_PROTOCOL_VERSION;
                self.send(from, ControlMessage::WrongVersion { protocol });
            }
            ControlMessage::Preview => self.preview(from),
            ControlMessage::ConfirmPolicy { name, binding } => {
                if binding != self.roster.policy_binding() {
                    self.preview(from);
                    return;
                }
                let Some(peer) = self.peers.get_mut(&from) else {
                    return;
                };
                peer.confirmed = Some(binding);
                if self.roster.member(from).is_none() {
                    self.add_member(from, name);
                    self.probe_rollback(from);
                }
                self.publish_roster();
            }
            ControlMessage::Hello { .. }
                if self.roster.member(from).is_none()
                    && (self.roster.cheats.synced().is_some()
                        || self.peers.get(&from).is_some_and(|peer| peer.reviewing)) =>
            {
                self.preview(from);
            }
            ControlMessage::Hello { name, .. } => {
                if let Some(member) = self.roster.member_mut(from) {
                    member.name = name;
                } else {
                    let text = format!("{} joined.", name.as_str());
                    self.add_member(from, name);
                    self.note(text);
                    self.probe_rollback(from);
                }
                self.publish_roster();
            }
            ControlMessage::RequestSeat { seat } => {
                if seat.is_none_or(|seat| self.roster.seated(seat).is_none()) {
                    self.assign_seat(from, seat);
                }
            }
            ControlMessage::SetReady { ready } => {
                if self.active.is_some() {
                    return;
                }
                let has_game_selected = self.roster.game.is_some();
                if let Some(member) = self.roster.member_mut(from) {
                    let effective = ready
                        && member.seat.is_some()
                        && (!has_game_selected || member.rom == RomStatus::HasGame);
                    if member.ready != effective {
                        member.ready = effective;
                        self.publish_roster();
                    }
                }
            }
            ControlMessage::RomStatus {
                rom_sha256,
                status,
                cold_aot,
            } => {
                let current = self.roster.game.as_ref().map(|game| game.rom_sha256);
                if current == Some(rom_sha256) {
                    if let Some(member) = self.roster.member_mut(from) {
                        if member.rom != status || status != RomStatus::HasGame {
                            member.ready = false;
                        }
                        member.rom = status;
                        member.cold_aot = (status == RomStatus::HasGame)
                            .then_some(cold_aot)
                            .flatten();
                        self.publish_roster();
                    }
                }
            }
            ControlMessage::LinkReport { worst_ping_ms } => {
                self.reported_ms.insert(from, worst_ping_ms);
            }
            ControlMessage::RollbackSupport {
                version,
                max_speculative_fields,
            } => {
                if let Some(link) = self.peers.get_mut(&from) {
                    let same = version == ROLLBACK_CAPABILITY_VERSION;
                    link.rollback = match same {
                        true => max_speculative_fields.min(MAX_SPECULATIVE_FIELDS),
                        false => 0,
                    };
                }
            }
            ControlMessage::MatchReady { id, offer, binding } => {
                let expected = self.roster.policy_binding();
                if let Some(active) = self.active.as_mut().filter(|active| {
                    active.plan.id == id && !active.started && active.playing.contains(&from)
                }) {
                    if binding != expected {
                        let block = StartBlock::Mismatch {
                            member: from,
                            field: crate::IdentityField::SimulationSettings,
                            expected: crate::hex(&expected.0),
                            found: crate::hex(&binding.0),
                        };
                        self.announce(ControlMessage::MatchRefused { id, block }, self.last_tick);
                        self.publish_roster();
                        return;
                    }
                    if let Some(offer) = decode_offer(&offer) {
                        active.offers.insert(from, offer);
                    }
                }
            }
            ControlMessage::SeatFrozen {
                id,
                member,
                held,
                next,
            } => {
                if let Some(active) = self.active.as_mut().filter(|active| active.plan.id == id) {
                    if let Some(reports) = active.drops.get_mut(&member) {
                        reports.insert(from, (held, next));
                    }
                }
            }
            _ => {}
        }
    }

    fn preview(&mut self, from: MemberId) {
        if let Some(peer) = self.peers.get_mut(&from) {
            peer.reviewing = true;
            self.publish_roster();
        }
    }

    /// The host decided something.
    fn on_announcement(&mut self, message: ControlMessage, now: Instant) {
        match message {
            ControlMessage::Roster { roster } if !self.is_host() => {
                if self.roster.policy_binding() != roster.policy_binding() {
                    if self.active.is_some() {
                        self.close("The host changed the game or cheats during the match.");
                        return;
                    }
                    self.confirmed = None;
                }
                self.status = RoomStatus::Open;
                let changed = |id| roster.member(id).is_some() != self.roster.member(id).is_some();
                let joined: Vec<String> = roster
                    .members
                    .iter()
                    .filter(|member| member.id != self.me && changed(member.id))
                    .map(|member| format!("{} joined.", member.name.as_str()))
                    .collect();
                if !self.roster.members.is_empty() {
                    joined.into_iter().for_each(|text| self.note(text));
                }
                if roster.game != self.roster.game {
                    self.outcome = None;
                }
                self.roster = roster;
            }
            ControlMessage::WrongVersion { protocol } => {
                self.close(&format!(
                    "The host runs another version of fn64 (room protocol {protocol}, \
                     yours is {ROOM_PROTOCOL_VERSION})."
                ));
            }
            ControlMessage::RollbackProbe { version } if !self.is_host() => {
                if version == ROLLBACK_CAPABILITY_VERSION {
                    self.rollback_probed = true;
                    if self.rollback_support != 0 {
                        self.report_rollback_support();
                    }
                }
            }
            ControlMessage::MatchPropose {
                plan,
                binding,
                max_speculative_fields,
            } => {
                if plan.player(self.me).is_some()
                    && (binding != self.roster.policy_binding()
                        || self.review_policy().is_some()
                        || self.roster.member(self.me).is_none())
                {
                    self.close("The proposed game or host cheats were not confirmed.");
                    return;
                }
                if self.active.is_some() {
                    self.finish_match(None);
                }
                self.outcome = None;
                let known = self.roster.game.as_ref().map(|game| game.rom_sha256);
                let playing = plan.player(self.me).is_some() && known == Some(plan.rom_sha256);
                if playing && max_speculative_fields > self.rollback_support {
                    self.close("The proposed match predicts input, which this app did not offer.");
                    return;
                }
                let admit = match max_speculative_fields {
                    0 => Lockstep::new,
                    _ => Lockstep::speculative,
                };
                let Ok(lockstep) = playing.then(|| admit(&plan, self.me)).transpose() else {
                    self.close("The proposed match plan is invalid.");
                    return;
                };
                self.active = Some(ActiveMatch {
                    lockstep,
                    saves: Vec::new(),
                    launched: false,
                    started: false,
                    since: now,
                    playing: plan.players.iter().map(|player| player.id).collect(),
                    offers: BTreeMap::new(),
                    drops: BTreeMap::new(),
                    stall_since: BTreeMap::new(),
                    stall_poll: None,
                    plan,
                    max_speculative_fields,
                });
                self.launch_when_ready();
            }
            ControlMessage::MatchRefused { id, block } if self.in_match(id) => {
                self.finish_match(Some(MatchOutcome::Refused(block)));
            }
            ControlMessage::MatchStart { id } if self.in_match(id) => {
                let active = self.active.as_mut().expect("in this match");
                active.started = true;
                if active.lockstep.is_some() {
                    self.out.push(Output::StartRunner);
                }
            }
            ControlMessage::SeatFreeze { id, member } if self.in_match(id) => {
                let active = self.active.as_mut().expect("in this match");
                if !active.playing.remove(&member) {
                    return;
                }
                active.stall_since.remove(&member);
                if let Some(lockstep) = active.lockstep.as_mut().filter(|_| member != self.me) {
                    let (held, next) = lockstep.freeze(member);
                    self.send_to_host(ControlMessage::SeatFrozen {
                        id,
                        member,
                        held,
                        next,
                    });
                }
            }
            ControlMessage::SeatDrop {
                id,
                member,
                effective,
                held,
            } if self.in_match(id) => {
                let active = self.active.as_mut().expect("in this match");
                if let Some(lockstep) = &mut active.lockstep {
                    lockstep.drop_member(member, effective, held);
                }
            }
            ControlMessage::MatchEnd { id } if self.in_match(id) => {
                self.finish_match(None);
                if self.is_host() {
                    self.publish_roster();
                }
            }
            _ => {}
        }
    }

    fn in_match(&self, id: MatchId) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.plan.id == id)
    }

    // --- Time -------------------------------------------------------------

    fn clock_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started_at).as_millis() as u64
    }

    /// Advance timers, lockstep stall attribution, and host timeouts.
    /// Returns `true` when a timer changed the view.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.last_tick = now;
        if self.is_closed() {
            return false;
        }
        let mut changed = self.update_stall_tracking(now);
        if self.is_host() {
            // Both deadlines run from PeerJoined, even on repeated preview requests.
            let expired: Vec<_> = self
                .peers
                .iter()
                .filter_map(|(&id, link)| {
                    let grace = if link.reviewing {
                        Duration::from_secs(60)
                    } else {
                        HELLO_GRACE
                    };
                    (id != MemberId::HOST
                        && now.duration_since(link.joined_at) >= grace
                        && self.roster.member(id).is_none())
                    .then_some(id)
                })
                .collect();
            for id in expired {
                self.moderate_remove(id, false, now);
                changed = true;
            }
        }
        if now < self.next_ping {
            return changed;
        }
        let warming = self.active.is_none()
            && self
                .peers
                .values()
                .any(|link| link.recent_ms.len() < WARMUP_PING_SAMPLES);
        self.next_ping = now + if warming { WARMUP_PING_INTERVAL } else { PING_INTERVAL };
        if !self.peers.is_empty() {
            let sent_ms = self.clock_ms(now);
            self.out
                .push(Output::Announce(ControlMessage::Ping { sent_ms }));
        }
        if let Some(worst_ping_ms) = self.peers.values().filter_map(Link::typical).max() {
            self.send_to_host(ControlMessage::LinkReport { worst_ping_ms });
        }
        if self.is_host() {
            self.expire_members(now);
        }
        changed
    }

    fn update_stall_tracking(&mut self, now: Instant) -> bool {
        let before = self.current_stall();
        let mut to_evict = Vec::new();
        if let Some(active) = &mut self.active {
            if active.started {
                if let Some(lockstep) = &active.lockstep {
                    let blocking = lockstep.blocking_peers();
                    if blocking.is_empty() {
                        active.stall_since.clear();
                        active.stall_poll = None;
                    } else {
                        let poll = lockstep.next_remote_poll();
                        active.stall_poll = Some(poll);
                        active.stall_since.retain(|id, _| blocking.contains(id));
                        for member in blocking {
                            let since = *active.stall_since.entry(member).or_insert(now);
                            if self.me == MemberId::HOST
                                && now.saturating_duration_since(since) >= STALL_EVICT_LIMIT
                            {
                                to_evict.push(member);
                            }
                        }
                    }
                } else {
                    active.stall_since.clear();
                    active.stall_poll = None;
                }
            }
        }
        for member in to_evict {
            let name = self.name_of(member);
            self.note(format!(
                "{name} stalled past {}s and was removed from the match.",
                STALL_EVICT_LIMIT.as_secs()
            ));
            self.member_gone(member, GoneReason::Stalled, now);
        }
        self.current_stall() != before
    }

    fn current_stall(&self) -> Option<StallAttribution> {
        let active = self.active.as_ref().filter(|active| active.started)?;
        let poll = active.stall_poll?;
        let mut members = Vec::new();
        let mut max_elapsed = Duration::ZERO;
        for (&member, &since) in &active.stall_since {
            let elapsed = self.last_tick.saturating_duration_since(since);
            if elapsed >= STALL_GRACE {
                members.push(member);
                if elapsed > max_elapsed {
                    max_elapsed = elapsed;
                }
            }
        }
        if members.is_empty() {
            return None;
        }
        // Quantize to 100 ms steps to avoid noisy RoomLink view churn.
        let quantized_ms = ((max_elapsed.as_millis() / 100) * 100).min(u32::MAX as u128) as u32;
        let evict_limit_ms = STALL_EVICT_LIMIT.as_millis().min(u32::MAX as u128) as u32;
        Some(StallAttribution {
            poll,
            members,
            stalled_ms: quantized_ms,
            evict_in_ms: evict_limit_ms.saturating_sub(quantized_ms),
            paused: true,
        })
    }

    fn expire_members(&mut self, now: Instant) {
        let Some(active) = &self.active else {
            return;
        };
        let silent = |id: &MemberId| {
            self.peers
                .get(id)
                .is_some_and(|link| now.duration_since(link.last_heard) >= SILENCE_LIMIT)
        };
        let unready = |id: &MemberId| {
            !active.started
                && !active.offers.contains_key(id)
                && now.saturating_duration_since(active.since) >= BOOT_LIMIT
        };
        let gone: Vec<MemberId> = active
            .playing
            .iter()
            .copied()
            .filter(|id| silent(id) || unready(id))
            .collect();
        for member in gone {
            self.member_gone(member, GoneReason::LeftRoom, now);
        }
    }

    // --- View -------------------------------------------------------------

    /// Current match phase without allocating a full [`RoomView`].
    pub fn phase(&self) -> MatchPhase {
        let mine = self
            .active
            .as_ref()
            .filter(|active| active.lockstep.is_some());
        match mine {
            Some(active) if active.started => MatchPhase::Playing,
            Some(_) => MatchPhase::Preparing,
            None if self.roster.playing || self.active.is_some() => MatchPhase::OthersPlaying,
            None => MatchPhase::Lobby,
        }
    }

    pub fn view(&self) -> RoomView {
        let playing = |id: MemberId| {
            self.active
                .as_ref()
                .is_some_and(|active| active.playing.contains(&id))
        };
        let stall = self.current_stall();
        let members = self
            .roster
            .members
            .iter()
            .map(|member| MemberView {
                id: member.id,
                name: member.name.as_str().to_owned(),
                seat: member.seat,
                rom: member.rom,
                ping_ms: self.peers.get(&member.id).and_then(|link| {
                    if self.active.is_none() {
                        link.warmed_typical()
                    } else {
                        link.typical()
                    }
                }),
                playing: playing(member.id),
                chat_muted: member.chat_muted,
                stalled: stall
                    .as_ref()
                    .is_some_and(|s| s.members.contains(&member.id)),
                ready: member.ready,
            })
            .collect();
        let mine = self
            .active
            .as_ref()
            .filter(|active| active.lockstep.is_some());
        let phase = self.phase();
        let ping_ms = self
            .peers
            .iter()
            .filter(|(&id, _)| playing(id))
            .filter_map(|(_, link)| link.typical())
            .max();
        RoomView {
            cheats: self.roster.cheats.clone(),
            review_policy: self.review_policy(),
            status: self.status.clone(),
            code: self.code.clone(),
            invite: self.invite.clone(),
            me: self.me,
            members,
            game: self.roster.game.clone(),
            chat: self.chat.iter().cloned().collect(),
            phase,
            start_block: self.start_block(),
            link: mine.map(|active| LinkStats {
                delay_ms: (f64::from(active.plan.delay) * FIELD_MS).round() as u32,
                ping_ms: ping_ms.unwrap_or(0),
            }),
            stall,
            public_listed: false,
            outcome: self.outcome.clone(),
            voice: super::voice::VoiceView::default(),
        }
    }
}

/// Polls of delay that hide a one-way trip of half `ping_ms`, assuming a game
/// that polls every field. A slower one only waits less often.
fn delay_for(ping_ms: u32) -> u8 {
    const MARGIN_MS: f64 = 8.0;
    let polls = ((f64::from(ping_ms) / 2.0 + MARGIN_MS) / FIELD_MS).ceil() + 1.0;
    polls.clamp(2.0, f64::from(MatchPlan::MAX_DELAY)) as u8
}

#[cfg(test)]
mod tests;
