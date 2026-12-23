//! What a room looks like from one member's app, for its UI and its runner.

pub use super::message::StartBlock;
use super::message::{GameRef, GoneReason, MemberId, RomStatus, Seat};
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEntry {
    /// `None` for a notice from the app itself.
    pub author: Option<String>,
    pub text: String,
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
    pub outcome: Option<MatchOutcome>,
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

    /// One sentence telling the player what stands in the way.
    pub fn explain(&self, block: &StartBlock) -> String {
        let name = |id: &MemberId| {
            self.member(*id).map_or_else(
                || "A player who left".to_owned(),
                |member| member.name.clone(),
            )
        };
        match block {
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
