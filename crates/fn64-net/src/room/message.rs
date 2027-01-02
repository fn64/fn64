//! What members may say to each other through the relay.
//!
//! Four encodings exist: bounded JSON control messages, fixed-layout match
//! frames, boot saves, and bounded best-effort voice frames. Anything else
//! fails to decode.

use super::speculation::MAX_SPECULATIVE_FIELDS;
use super::voice::{VoiceCodecId, VoiceFrame};
use fn64_runtime::multiplayer::wire::WireDatagram;
use fn64_runtime::{ContInput, ControllerPort, ControllerPortSet, SimulationStateDigest};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

/// Bump on any change to these messages. Members with another version are
/// turned away with an explanation. Rollback has its own version instead: its
/// messages and field appear only once the host opts in, and a member that
/// does not know them keeps playing delayed lockstep.
pub const ROOM_PROTOCOL_VERSION: u16 = 5;
pub const CHAT_CHAR_LIMIT: usize = 280;
pub const MAX_CONTROL_BYTES: usize = 16 * 1024;

const MAGIC: [u8; 5] = *b"FN6R\x01";
const KIND_CONTROL: u8 = 1;
const KIND_MATCH_FRAME: u8 = 2;
const KIND_BOOT_SAVE: u8 = 3;
const KIND_VOICE_FRAME: u8 = 4;
const NAME_CHAR_LIMIT: usize = 24;
const TITLE_CHAR_LIMIT: usize = 64;
const PAD_BYTES: usize = 4;

/// The relay's ID for a member. The host is always 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemberId(pub u8);

impl MemberId {
    pub const HOST: Self = Self(0);
}

/// A controller port a member can hold. A member without one is watching.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Seat(ControllerPort);

impl Seat {
    pub const ALL: [Self; 4] = [
        Self(ControllerPort::PORT_1),
        Self(ControllerPort::PORT_2),
        Self(ControllerPort::PORT_3),
        Self(ControllerPort::PORT_4),
    ];

    /// `number` counts from 1, as printed on the console.
    pub fn from_number(number: u8) -> Option<Self> {
        Self::ALL.get(usize::from(number).checked_sub(1)?).copied()
    }

    pub const fn port(self) -> ControllerPort {
        self.0
    }

    pub const fn index(self) -> usize {
        self.0.index()
    }
}

impl From<Seat> for u8 {
    fn from(seat: Seat) -> Self {
        seat.index() as Self + 1
    }
}

impl TryFrom<u8> for Seat {
    type Error = &'static str;

    fn try_from(number: u8) -> Result<Self, Self::Error> {
        Self::from_number(number).ok_or("a seat is 1 to 4")
    }
}

impl fmt::Display for Seat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "P{}", u8::from(*self))
    }
}

/// Fixed-size bytes written as lowercase hex in control messages.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Hex<const N: usize>(pub [u8; N]);

/// Fresh per match; also the runner's session ID.
pub type MatchId = Hex<16>;

impl<const N: usize> fmt::Debug for Hex<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::hex(&self.0))
    }
}

impl<const N: usize> From<Hex<N>> for String {
    fn from(value: Hex<N>) -> Self {
        crate::hex(&value.0)
    }
}

impl<const N: usize> TryFrom<String> for Hex<N> {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        crate::parse_hex(&value)
            .map(Self)
            .ok_or("wrong number of hexadecimal digits")
    }
}

/// Characters that would let one member's text imitate or reorder other lines.
fn is_disruptive(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Text cleaned of control characters, trimmed, and cut to a limit.
fn clean(text: &str, limit: usize) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !is_disruptive(*c))
        .collect();
    let cut: String = text.trim().chars().take(limit).collect();
    cut.trim_end().to_owned()
}

macro_rules! bounded_text {
    ($(#[$doc:meta])* $name:ident, $limit:expr) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Cleans `text`; `None` when nothing printable is left.
            pub fn new(text: &str) -> Option<Self> {
                let text = clean(text, $limit);
                (!text.is_empty()).then_some(Self(text))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<$name> for String {
            fn from(text: $name) -> Self {
                text.0
            }
        }

        /// Members send clean text, so received text that is not is refused.
        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(text: String) -> Result<Self, Self::Error> {
                match Self::new(&text) {
                    Some(clean) if clean.0 == text => Ok(clean),
                    _ => Err("text is empty, too long, or has control characters"),
                }
            }
        }
    };
}

bounded_text!(
    /// One chat line of at most [`CHAT_CHAR_LIMIT`] characters.
    ChatText,
    CHAT_CHAR_LIMIT
);
bounded_text!(MemberName, NAME_CHAR_LIMIT);
bounded_text!(GameTitle, TITLE_CHAR_LIMIT);

/// Which game a room plays, by content. Nothing here helps obtain it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameRef {
    pub rom_sha256: Hex<32>,
    pub title: GameTitle,
    /// Header bytes 0x3B..0x3F, which other versions of a game share in part.
    pub game_code: Hex<4>,
}

impl GameRef {
    /// Whether `other` looks like another version of this game: the same media
    /// format and cartridge ID, whatever the region or contents.
    pub fn same_family(&self, other_code: [u8; 4]) -> bool {
        let family = &self.game_code.0[..3];
        family.iter().all(u8::is_ascii_alphanumeric) && family == &other_code[..3]
    }
}

/// Where a member stands with the room's game.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RomStatus {
    /// Still looking through its library, or the room has no game yet.
    #[default]
    Checking,
    HasGame,
    DifferentVersion,
    MissingGame,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub id: MemberId,
    pub name: MemberName,
    pub seat: Option<Seat>,
    pub rom: RomStatus,
    /// Host-independent cold Static AOT build key for the room's game, if this
    /// member has an intact, trial-passed cold build (without machine-local
    /// `PlayObserved` pages). `None` means Dynamic fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_aot: Option<Hex<32>>,
    /// Host-controlled per-peer chat mute flag.
    #[serde(default)]
    pub chat_muted: bool,
    /// Per-player lobby readiness toggle (Room Protocol v5).
    #[serde(default)]
    pub ready: bool,
}

/// The host's complete, authoritative state of the room.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Roster {
    pub cheats: super::OnlineCheatsPolicy,
    pub policy_revision: u64,
    pub members: Vec<Member>,
    pub game: Option<GameRef>,
    /// Whether some members are playing, for those who joined since.
    pub playing: bool,
}

impl Roster {
    pub fn policy_binding(&self) -> Hex<32> {
        self.cheats.binding(
            self.game.as_ref().map(|game| game.rom_sha256),
            self.policy_revision,
        )
    }

    pub fn member(&self, id: MemberId) -> Option<&Member> {
        self.members.iter().find(|member| member.id == id)
    }

    pub(crate) fn member_mut(&mut self, id: MemberId) -> Option<&mut Member> {
        self.members.iter_mut().find(|member| member.id == id)
    }

    pub fn seated(&self, seat: Seat) -> Option<&Member> {
        self.members.iter().find(|member| member.seat == Some(seat))
    }
}

/// One member's part in a match. Without a port it watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchPlayer {
    pub id: MemberId,
    pub seat: Option<Seat>,
}

impl MatchPlayer {
    pub fn ports(&self) -> ControllerPortSet {
        ControllerPortSet::from_ports(self.seat.map(Seat::port))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SaveKind {
    Cartridge,
    ControllerPak,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveRef {
    pub kind: SaveKind,
    pub sha256: Hex<32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchPlan {
    pub id: MatchId,
    pub rom_sha256: Hex<32>,
    pub players: Vec<MatchPlayer>,
    pub delay: u8,
    /// Saves the host sends before anyone boots.
    pub saves: Vec<SaveRef>,
    /// Negotiated cold Static AOT build key when every participating member
    /// advertises an identical cold-AOT build. `None` runs Dynamic (`--no-native`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_aot: Option<Hex<32>>,
}

impl MatchPlan {
    pub const MAX_DELAY: u8 = 15;

    pub fn player(&self, id: MemberId) -> Option<&MatchPlayer> {
        self.players.iter().find(|player| player.id == id)
    }

    pub fn ports(&self) -> ControllerPortSet {
        ControllerPortSet::from_ports(self.players.iter().flat_map(|player| player.ports().iter()))
    }

    /// The runner's window: twice the delay plus two is the protocol minimum,
    /// and the slack absorbs digests that trail their inputs.
    pub fn capacity(&self) -> u16 {
        u16::from(self.delay) * 2 + 8
    }

    pub(super) fn is_well_formed(&self) -> bool {
        let distinct = |mut keys: Vec<u8>| {
            let len = keys.len();
            keys.sort_unstable();
            keys.dedup();
            keys.len() == len
        };
        !self.ports().is_empty()
            && self.players.len() <= Seat::ALL.len()
            && self.saves.len() <= 2
            && self.delay <= Self::MAX_DELAY
            && distinct(self.players.iter().map(|player| player.id.0).collect())
            && distinct(
                self.players
                    .iter()
                    .filter_map(|player| player.seat.map(u8::from))
                    .collect(),
            )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GoneReason {
    /// The player closed the game.
    Closed,
    /// The runner failed or was killed.
    Crashed,
    /// The game never became ready.
    DidNotStart,
    /// The member's app left or stopped responding.
    LeftRoom,
    /// The host kicked or banned the member from the room.
    Kicked,
    /// The member stalled the lockstep input window past the timeout grace.
    Stalled,
}

/// One member's pads at one poll, in ascending port order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldInput {
    pub poll: u64,
    pub pads: Vec<Hex<PAD_BYTES>>,
}

/// Why a match cannot start, naming the member to talk to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "why", rename_all = "kebab-case", deny_unknown_fields)]
pub enum StartBlock {
    NotHost,
    ReviewingCheats {
        member: MemberId,
    },
    NoGame,
    NeedPlayers,
    MatchRunning,
    CheckingGame {
        member: MemberId,
    },
    MissingGame {
        member: MemberId,
    },
    DifferentVersion {
        member: MemberId,
    },
    /// Identities differ; `field` names the first difference from the host.
    Mismatch {
        member: MemberId,
        field: crate::IdentityField,
        expected: String,
        found: String,
    },
    DidNotStart {
        member: MemberId,
    },
}

fn is_zero(fields: &u8) -> bool {
    *fields == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ControlMessage {
    Preview,
    ConfirmPolicy {
        name: MemberName,
        binding: Hex<32>,
    },
    Hello {
        protocol: u16,
        name: MemberName,
    },
    /// Host to a newcomer whose app speaks another protocol version.
    WrongVersion {
        protocol: u16,
    },
    Roster {
        roster: Roster,
    },
    RequestSeat {
        seat: Option<Seat>,
    },
    /// Toggle this seated player's lobby readiness (Room Protocol v5).
    SetReady {
        ready: bool,
    },
    RomStatus {
        rom_sha256: Hex<32>,
        status: RomStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cold_aot: Option<Hex<32>>,
    },
    Chat {
        text: ChatText,
    },
    Ping {
        sent_ms: u64,
    },
    Pong {
        sent_ms: u64,
    },
    /// The sender's slowest round trip, from which the host picks the delay.
    LinkReport {
        worst_ping_ms: u32,
    },
    /// Host, once it has opted in to rollback: who supports this version?
    RollbackProbe {
        version: u16,
    },
    /// The answer, from members that do. All others stay silent.
    RollbackSupport {
        version: u16,
        max_speculative_fields: u8,
    },
    MatchPropose {
        binding: Hex<32>,
        plan: MatchPlan,
        /// Guest fields a runner may predict. Absent means delayed lockstep.
        #[serde(default, skip_serializing_if = "is_zero")]
        max_speculative_fields: u8,
    },
    /// The sender's runner has booted. `offer` is its handshake offer.
    MatchReady {
        binding: Hex<32>,
        id: MatchId,
        offer: String,
    },
    MatchRefused {
        id: MatchId,
        block: StartBlock,
    },
    MatchStart {
        id: MatchId,
    },
    RunnerGone {
        id: MatchId,
        reason: GoneReason,
    },
    /// Host: stop accepting this member's input and report what you hold.
    SeatFreeze {
        id: MatchId,
        member: MemberId,
    },
    SeatFrozen {
        id: MatchId,
        member: MemberId,
        held: Vec<HeldInput>,
        /// First poll the sender holds no input for.
        next: u64,
    },
    /// Host: from `effective` on, this member's ports are idle. `held` fills
    /// in earlier input some members never received.
    SeatDrop {
        id: MatchId,
        member: MemberId,
        effective: u64,
        held: Vec<HeldInput>,
    },
    Desync {
        id: MatchId,
        poll: u64,
        /// The member whose game differs from all the others, if one does.
        odd: Option<MemberId>,
    },
    MatchEnd {
        id: MatchId,
    },
}

/// Host save data every runner boots from. Held in memory and in the match's
/// own folder, never in a member's save folder.
#[derive(Clone, PartialEq, Eq)]
pub struct BootSave {
    pub kind: SaveKind,
    bytes: Vec<u8>,
}

impl fmt::Debug for BootSave {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BootSave({:?}, {} bytes)", self.kind, self.bytes.len())
    }
}

impl BootSave {
    /// `None` unless `bytes` is exactly the size of such a save device, all of
    /// which are smaller than any cartridge ROM.
    pub fn new(kind: SaveKind, bytes: Vec<u8>) -> Option<Self> {
        let sized = match kind {
            SaveKind::Cartridge => matches!(bytes.len(), 512 | 2048 | 0x8000 | 0x2_0000),
            SaveKind::ControllerPak => bytes.len() == 0x8000,
        };
        sized.then_some(Self { kind, bytes })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn reference(&self) -> SaveRef {
        SaveRef {
            kind: self.kind,
            sha256: Hex(Sha256::digest(&self.bytes).into()),
        }
    }
}

/// Pads and state digests one member produced since its last frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MatchFrame {
    /// The sender's pads by poll. Every entry covers exactly its ports.
    pub inputs: Vec<(u64, Vec<ContInput>)>,
    pub digests: Vec<(u64, SimulationStateDigest)>,
}

impl MatchFrame {
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty() && self.digests.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomMessage {
    Control(ControlMessage),
    Frame { id: MatchId, frame: MatchFrame },
    BootSave { id: MatchId, save: BootSave },
    Voice(VoiceFrame),
}

#[derive(Debug, thiserror::Error)]
pub enum MessageError {
    #[error("not a room message of this version")]
    Foreign,
    #[error("unknown room message kind {0}")]
    UnknownKind(u8),
    #[error("control message of {0} bytes exceeds {MAX_CONTROL_BYTES}")]
    ControlTooLarge(usize),
    #[error("invalid control message: {0}")]
    Control(#[from] serde_json::Error),
    #[error("malformed match plan")]
    Plan,
    #[error("malformed match frame")]
    Frame,
    #[error("a boot save must be exactly one save device")]
    BootSave,
    #[error("malformed voice frame")]
    Voice,
}

impl RoomMessage {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        match self {
            Self::Control(message) => {
                out.push(KIND_CONTROL);
                serde_json::to_writer(&mut out, message).expect("control messages serialize");
            }
            Self::Frame { id, frame } => {
                out.push(KIND_MATCH_FRAME);
                out.extend(id.0);
                out.push(frame.inputs.len() as u8);
                for (poll, pads) in &frame.inputs {
                    out.extend(poll.to_le_bytes());
                    out.push(pads.len() as u8);
                    out.extend(pads.iter().flat_map(|pad| pad_bytes(*pad)));
                }
                for (poll, digest) in &frame.digests {
                    out.extend(poll.to_le_bytes());
                    out.extend(digest.as_bytes());
                }
            }
            Self::BootSave { id, save } => {
                out.push(KIND_BOOT_SAVE);
                out.extend(id.0);
                out.push(save.kind as u8);
                out.extend(&save.bytes);
            }
            Self::Voice(frame) => {
                out.push(KIND_VOICE_FRAME);
                out.push(frame.codec.as_u8());
                out.push(frame.flags);
                out.extend(frame.seq.to_le_bytes());
                out.extend(frame.timestamp_samples.to_le_bytes());
                out.extend((frame.payload.len() as u16).to_le_bytes());
                out.extend(&frame.payload);
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, MessageError> {
        let (&kind, body) = bytes
            .strip_prefix(&MAGIC)
            .and_then(<[u8]>::split_first)
            .ok_or(MessageError::Foreign)?;
        match kind {
            KIND_CONTROL if body.len() > MAX_CONTROL_BYTES => {
                Err(MessageError::ControlTooLarge(body.len()))
            }
            KIND_CONTROL => {
                let message = serde_json::from_slice(body)?;
                if matches!(
                    &message,
                    ControlMessage::MatchPropose { plan, max_speculative_fields, .. }
                        if !plan.is_well_formed()
                            || *max_speculative_fields > MAX_SPECULATIVE_FIELDS
                ) {
                    return Err(MessageError::Plan);
                }
                Ok(Self::Control(message))
            }
            KIND_MATCH_FRAME => decode_frame(body).ok_or(MessageError::Frame),
            KIND_BOOT_SAVE => decode_boot_save(body).ok_or(MessageError::BootSave),
            KIND_VOICE_FRAME => decode_voice_frame(body).ok_or(MessageError::Voice),
            kind => Err(MessageError::UnknownKind(kind)),
        }
    }
}

pub(crate) fn pad_bytes(pad: ContInput) -> [u8; PAD_BYTES] {
    let [low, high] = pad.button.to_le_bytes();
    [low, high, pad.stick_x as u8, pad.stick_y as u8]
}

pub(crate) fn pad_from_bytes([low, high, x, y]: [u8; PAD_BYTES]) -> ContInput {
    ContInput {
        button: u16::from_le_bytes([low, high]),
        stick_x: x as i8,
        stick_y: y as i8,
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk()?;
    *bytes = rest;
    Some(*head)
}

fn decode_frame(mut body: &[u8]) -> Option<RoomMessage> {
    let id = Hex(take(&mut body)?);
    let [count] = take(&mut body)?;
    let mut frame = MatchFrame::default();
    for _ in 0..count {
        let poll = u64::from_le_bytes(take(&mut body)?);
        let [pads] = take(&mut body)?;
        if usize::from(pads) > Seat::ALL.len() {
            return None;
        }
        let pads = (0..pads)
            .map(|_| take(&mut body).map(pad_from_bytes))
            .collect::<Option<_>>()?;
        frame.inputs.push((poll, pads));
    }
    while !body.is_empty() {
        let poll = u64::from_le_bytes(take(&mut body)?);
        let digest = SimulationStateDigest::from_bytes(take(&mut body)?);
        frame.digests.push((poll, digest));
    }
    (frame.digests.len() <= usize::from(u8::MAX)).then_some(RoomMessage::Frame { id, frame })
}

fn decode_boot_save(mut body: &[u8]) -> Option<RoomMessage> {
    let id = Hex(take(&mut body)?);
    let kind = match take(&mut body)? {
        [0] => SaveKind::Cartridge,
        [1] => SaveKind::ControllerPak,
        _ => return None,
    };
    let save = BootSave::new(kind, body.to_vec())?;
    Some(RoomMessage::BootSave { id, save })
}

fn decode_voice_frame(mut body: &[u8]) -> Option<RoomMessage> {
    let [codec_raw] = take(&mut body)?;
    let codec = VoiceCodecId::from_u8(codec_raw)?;
    let [flags] = take(&mut body)?;
    let seq = u16::from_le_bytes(take(&mut body)?);
    let timestamp_samples = u32::from_le_bytes(take(&mut body)?);
    let payload_len = usize::from(u16::from_le_bytes(take(&mut body)?));
    if body.len() != payload_len || !VoiceFrame::is_valid_header(codec, flags, payload_len) {
        return None;
    }
    let frame = VoiceFrame {
        codec,
        flags,
        seq,
        timestamp_samples,
        payload: body.to_vec(),
    };
    Some(RoomMessage::Voice(frame))
}

/// Decode a [`ControlMessage::MatchReady`] offer.
pub(crate) fn decode_offer(hex: &str) -> Option<fn64_runtime::multiplayer::wire::HandshakeConfig> {
    let bytes: Option<Vec<u8>> = hex
        .is_ascii()
        .then(|| hex.as_bytes().chunks(2))?
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect();
    match WireDatagram::decode(&bytes?) {
        Ok(WireDatagram::HandshakeOffer { config, .. }) => Some(config),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> MatchId {
        Hex([3; 16])
    }

    fn control(json: &str) -> Result<RoomMessage, MessageError> {
        let mut bytes = MAGIC.to_vec();
        bytes.push(KIND_CONTROL);
        bytes.extend(json.as_bytes());
        RoomMessage::decode(&bytes)
    }

    #[test]
    fn every_kind_of_message_round_trips() {
        let pad = ContInput {
            button: 0x9001,
            stick_x: -80,
            stick_y: 7,
        };
        let plan = MatchPlan {
            id: id(),
            rom_sha256: Hex([1; 32]),
            players: vec![MatchPlayer {
                id: MemberId(0),
                seat: Seat::from_number(3),
            }],
            delay: 4,
            saves: vec![],
            cold_aot: Some(Hex([0xCC; 32])),
        };
        for message in [
            RoomMessage::Control(ControlMessage::SetReady { ready: true }),
            RoomMessage::Control(ControlMessage::Chat {
                text: ChatText::new("gg \u{1F3AE}").unwrap(),
            }),
            RoomMessage::Control(ControlMessage::MatchPropose {
                plan: plan.clone(),
                binding: Hex([0; 32]),
                max_speculative_fields: 0,
            }),
            RoomMessage::Control(ControlMessage::MatchPropose {
                plan,
                binding: Hex([0; 32]),
                max_speculative_fields: 2,
            }),
            RoomMessage::Control(ControlMessage::RollbackProbe { version: 1 }),
            RoomMessage::Control(ControlMessage::RollbackSupport {
                version: 1,
                max_speculative_fields: 2,
            }),
            RoomMessage::Control(ControlMessage::SeatDrop {
                id: id(),
                member: MemberId(2),
                effective: u64::MAX,
                held: vec![HeldInput {
                    poll: 9,
                    pads: vec![Hex(pad_bytes(pad))],
                }],
            }),
            RoomMessage::Frame {
                id: id(),
                frame: MatchFrame {
                    inputs: vec![(8, vec![pad, ContInput::default()]), (9, vec![])],
                    digests: vec![(1, SimulationStateDigest::from_bytes([5; 32]))],
                },
            },
            RoomMessage::BootSave {
                id: id(),
                save: BootSave::new(SaveKind::Cartridge, vec![1; 2048]).unwrap(),
            },
            RoomMessage::Voice(VoiceFrame {
                codec: VoiceCodecId::ImaAdpcm16kMono,
                flags: 0,
                seq: 42,
                timestamp_samples: 6400,
                payload: vec![0x34; super::super::voice::IMA_ADPCM_16K_MONO_PAYLOAD_BYTES],
            }),
            RoomMessage::Voice(VoiceFrame {
                codec: VoiceCodecId::ImaAdpcm16kMono,
                flags: super::super::voice::VOICE_FLAG_END_OF_TALKSPURT,
                seq: 43,
                timestamp_samples: 6720,
                payload: Vec::new(),
            }),
        ] {
            let bytes = message.encode();
            assert_eq!(RoomMessage::decode(&bytes).unwrap(), message);
            for len in 0..MAGIC.len() + 1 {
                assert!(RoomMessage::decode(&bytes[..len]).is_err());
            }
        }
    }

    #[test]
    fn a_lockstep_proposal_is_the_one_older_members_read() {
        let plan = MatchPlan {
            id: id(),
            rom_sha256: Hex([1; 32]),
            players: vec![MatchPlayer {
                id: MemberId(0),
                seat: Seat::from_number(1),
            }],
            delay: 2,
            saves: vec![],
            cold_aot: None,
        };
        let propose = |max_speculative_fields| {
            RoomMessage::Control(ControlMessage::MatchPropose {
                plan: plan.clone(),
                binding: Hex([2; 32]),
                max_speculative_fields,
            })
            .encode()
        };
        // Protocol 5 before rollback wrote exactly these bytes.
        let (rom, binding) = ("01".repeat(32), "02".repeat(32));
        let plan_json = format!(
            r#"{{"id":"{}","rom_sha256":"{rom}","players":[{{"id":0,"seat":1}}],"delay":2,"saves":[]}}"#,
            "03".repeat(16)
        );
        let json =
            format!(r#"{{"type":"match-propose","binding":"{binding}","plan":{plan_json}}}"#);
        assert_eq!(&propose(0)[MAGIC.len() + 1..], json.as_bytes());
        assert!(RoomMessage::decode(&propose(2)).is_ok());
        assert!(matches!(
            RoomMessage::decode(&propose(3)),
            Err(MessageError::Plan)
        ));
    }

    #[test]
    fn nothing_rom_shaped_has_an_encoding() {
        let mut image = vec![0; 0x10_0000];
        image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        for kind in [SaveKind::Cartridge, SaveKind::ControllerPak] {
            assert!(BootSave::new(kind, image.clone()).is_none());
        }
        assert!(RoomMessage::decode(&image).is_err());
        for kind in 0..=u8::MAX {
            let mut bytes = MAGIC.to_vec();
            bytes.push(kind);
            bytes.extend([0; 17]);
            bytes.extend(&image);
            assert!(RoomMessage::decode(&bytes).is_err(), "kind {kind}");
        }
        // Control messages take neither extra fields nor oversized ones.
        assert!(control(r#"{"type":"chat","text":"hi"}"#).is_ok());
        assert!(control(r#"{"type":"chat","text":"hi","rom":"8037"}"#).is_err());
        assert!(control(r#"{"type":"rom","bytes":"8037"}"#).is_err());
        let long = "8".repeat(CHAT_CHAR_LIMIT + 1);
        assert!(control(&format!(r#"{{"type":"chat","text":"{long}"}}"#)).is_err());
        assert!(matches!(
            control(&" ".repeat(MAX_CONTROL_BYTES + 1)),
            Err(MessageError::ControlTooLarge(_))
        ));
    }

    #[test]
    fn chat_is_cleaned_when_sent_and_refused_unclean_when_received() {
        let typed = format!("  a\u{202E}b\n\u{7}c {}", "x".repeat(400));
        let text = ChatText::new(&typed).unwrap();
        assert!(text.as_str().starts_with("ab c x"));
        assert_eq!(text.as_str().chars().count(), CHAT_CHAR_LIMIT);
        assert_eq!(ChatText::new(" \n\u{202E} "), None);
        assert!(ChatText::try_from("a\u{202E}b".to_owned()).is_err());
        assert!(ChatText::try_from("a\nb".to_owned()).is_err());
    }

    #[test]
    fn a_plan_must_seat_each_member_and_port_once() {
        let player = |id, seat| MatchPlayer {
            id: MemberId(id),
            seat: Seat::from_number(seat),
        };
        let plan = |players| MatchPlan {
            id: id(),
            rom_sha256: Hex([1; 32]),
            players,
            delay: 2,
            saves: vec![],
            cold_aot: None,
        };
        assert!(plan(vec![player(0, 1), player(1, 4), player(2, 0)]).is_well_formed());
        assert!(!plan(vec![player(0, 1), player(1, 1)]).is_well_formed());
        assert!(!plan(vec![player(0, 1), player(0, 2)]).is_well_formed());
        assert!(!plan(vec![player(0, 0)]).is_well_formed());
        assert!(!plan(vec![]).is_well_formed());
    }
}
