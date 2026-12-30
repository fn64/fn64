//! What a room looks like from one member's app, for its UI and its runner.

pub use super::message::StartBlock;
use super::message::{GameRef, GoneReason, MemberId, RomStatus, Seat};
use super::voice::VoiceView;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoomStatus {
    #[default]
    Connecting,
    Open,
    /// The room is over for this member, and why.
    Closed(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatchPhase {
    #[default]
    Lobby,
    /// Games are booting; nobody has started playing.
    Preparing,
    Playing,
    /// Others are playing without this member.
    OthersPlaying,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberView {
    pub id: MemberId,
    pub name: String,
    pub seat: Option<Seat>,
    pub rom: RomStatus,
    pub ping_ms: Option<u32>,
    pub playing: bool,
    /// True when the host has muted this peer's room chat messages.
    #[serde(default)]
    pub chat_muted: bool,
    /// True when this peer is currently stalling lockstep past the grace window.
    #[serde(default)]
    pub stalled: bool,
    /// True when this seated player explicitly toggled Ready in the lobby (v5).
    #[serde(default)]
    pub ready: bool,
}

/// Alias for [`MemberView`] used by moderation UI hooks.
pub type PeerView = MemberView;

/// Lockstep stall attribution when one or more peers stop supplying inputs past
/// the grace window, pausing lockstep until they recover or are evicted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StallAttribution {
    pub poll: u64,
    pub members: Vec<MemberId>,
    pub stalled_ms: u32,
    pub evict_in_ms: u32,
    pub paused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEntry {
    /// `None` for a notice from the app itself.
    pub author: Option<String>,
    pub text: String,
    /// Local receipt enrichment: sender's seat (`P1`-`P4`) when received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<Seat>,
    /// Local receipt enrichment: UTC Unix timestamp in seconds when received.
    #[serde(default)]
    pub received_at_unix_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkStats {
    /// Time from a button press to the poll that uses it.
    pub delay_ms: u32,
    /// Slowest round trip to another member.
    pub ping_ms: u32,
}

/// The last thing that ended or changed a match, until the next one starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatchOutcome {
    Refused(StartBlock),
    Desync {
        poll: u64,
        odd: Option<String>,
    },
    RunnerGone {
        name: String,
        mine: bool,
        seat: Option<Seat>,
        reason: GoneReason,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomView {
    pub cheats: super::OnlineCheatsPolicy,
    pub review_policy: Option<super::Hex<32>>,
    pub status: RoomStatus,
    pub code: String,
    /// Link others can join with.
    pub invite: String,
    pub me: MemberId,
    pub members: Vec<MemberView>,
    pub game: Option<GameRef>,
    pub chat: Vec<ChatEntry>,
    pub phase: MatchPhase,
    /// Why the host cannot start a match right now.
    pub start_block: Option<StartBlock>,
    /// Present while this member plays.
    pub link: Option<LinkStats>,
    /// Present while lockstep is auto-paused waiting on stalled peer input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall: Option<StallAttribution>,
    /// True when this host room is currently advertised in the relay's hash-only
    /// public `LOBBY` directory. Always `false` for private rooms and guests.
    #[serde(default)]
    pub public_listed: bool,
    pub outcome: Option<MatchOutcome>,
    /// Live local & per-peer room voice state.
    #[serde(default)]
    pub voice: VoiceView,
}

impl Default for MemberId {
    fn default() -> Self {
        Self::HOST
    }
}

impl RoomView {
    pub fn is_host(&self) -> bool {
        self.me == MemberId::HOST
    }

    pub fn is_open(&self) -> bool {
        self.status == RoomStatus::Open
    }

    pub fn member(&self, id: MemberId) -> Option<&MemberView> {
        self.members.iter().find(|member| member.id == id)
    }

    pub fn seated(&self, seat: Seat) -> Option<&MemberView> {
        self.members.iter().find(|member| member.seat == Some(seat))
    }

    /// One-line HUD attribution when lockstep is paused waiting on stalled peer(s).
    pub fn explain_stall(&self) -> Option<String> {
        let stall = self.stall.as_ref()?;
        let names: Vec<String> = stall
            .members
            .iter()
            .map(|id| {
                self.member(*id).map_or_else(
                    || format!("Player {}", id.0 + 1),
                    |member| member.name.clone(),
                )
            })
            .collect();
        let who = if names.is_empty() {
            "a peer".to_owned()
        } else {
            names.join(", ")
        };
        let secs = f64::from(stall.stalled_ms) / 1000.0;
        let remain = f64::from(stall.evict_in_ms) / 1000.0;
        Some(format!(
            "Waiting for {who} (paused · {secs:.1}s, timeout in {remain:.1}s)"
        ))
    }

    pub fn is_speaking(&self, id: MemberId) -> bool {
        if id == self.me {
            self.voice.local_speaking
        } else {
            self.voice.peers.get(&id).is_some_and(|peer| peer.speaking)
        }
    }

    pub fn voice_level(&self, id: MemberId) -> f32 {
        if id == self.me {
            self.voice.local_level()
        } else {
            self.voice.peers.get(&id).map_or(0.0, |peer| peer.level())
        }
    }

    /// One sentence telling the player what stands in the way.
    pub fn explain(&self, block: &StartBlock) -> String {
        let name = |id: &MemberId| {
            self.member(*id).map_or_else(
                || "A player who left".to_owned(),
                |member| member.name.clone(),
            )
        };
        match block {
            StartBlock::ReviewingCheats { member } => {
                format!("Waiting for {} to review host cheats.", name(member))
            }
            StartBlock::NotHost => "The host starts the match.".to_owned(),
            StartBlock::NoGame => "Pick a game from your library first.".to_owned(),
            StartBlock::NeedPlayers => "Waiting for another player.".to_owned(),
            StartBlock::MatchRunning => "A match is already running.".to_owned(),
            StartBlock::CheckingGame { member } => {
                format!("Checking {}'s library for the game.", name(member))
            }
            StartBlock::MissingGame { member } => {
                format!("{} does not have this game.", name(member))
            }
            StartBlock::DifferentVersion { member } => {
                format!("{} has a different version of this game.", name(member))
            }
            StartBlock::Mismatch { member, field, .. } => {
                format!("{}'s {field} does not match the host's.", name(member))
            }
            StartBlock::DidNotStart { member } => {
                format!("{}'s game did not start.", name(member))
            }
        }
    }
}
