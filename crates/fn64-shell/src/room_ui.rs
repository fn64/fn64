//! Shows a [`RoomView`] through `fn64-ui`'s Couch types, and turns the
//! player's Couch commands into room commands. The home window and the in-game
//! drawer share both directions.

use std::sync::Arc;

use fn64_net::room::{
    ChatText, GoneReason, MatchOutcome, MatchPhase, MemberName, RomStatus, RoomCommand, RoomView,
    Seat,
};
use fn64_ui::couch::{
    ChatLine, CouchCommand, CouchPort, LinkQuality, MemberGame, PortOccupant, RoomInfo, RoomMember,
    RoomNotice, RoomPhase,
};

/// A room view with every sentence the UI borrows already written.
pub struct RoomScreen {
    view: Arc<RoomView>,
    start_block: Option<String>,
    notice: Option<Notice>,
}

enum Notice {
    Desync(String),
    RunnerGone { title: String, detail: String },
    Refused(String),
}

impl RoomScreen {
    pub fn new(view: Arc<RoomView>) -> Self {
        Self {
            start_block: view.start_block.as_ref().map(|block| view.explain(block)),
            notice: view.outcome.as_ref().map(|outcome| notice(&view, outcome)),
            view,
        }
    }

    pub fn members(&self) -> Vec<RoomMember<'_>> {
        self.view
            .members
            .iter()
            .map(|member| RoomMember {
                id: member.id.0,
                name: &member.name,
                seat: member.seat.map(u8::from),
                game: match member.rom {
                    RomStatus::Checking => MemberGame::Checking,
                    RomStatus::HasGame => MemberGame::Ready,
                    RomStatus::DifferentVersion => MemberGame::DifferentVersion,
                    RomStatus::MissingGame => MemberGame::Missing,
                },
                ping_ms: member.ping_ms,
                me: member.id == self.view.me,
                host: member.id == fn64_net::room::MemberId::HOST,
            })
            .collect()
    }

    /// `members` comes from [`Self::members`].
    pub fn info<'a>(&'a self, members: &'a [RoomMember<'a>]) -> RoomInfo<'a> {
        RoomInfo {
            code: &self.view.code,
            is_host: self.view.is_host(),
            game: self.view.game.as_ref().map(|game| game.title.as_str()),
            members,
            phase: match self.view.phase {
                MatchPhase::Lobby => RoomPhase::Lobby,
                MatchPhase::Preparing => RoomPhase::Preparing,
                MatchPhase::Playing => RoomPhase::Playing,
                MatchPhase::OthersPlaying => RoomPhase::OthersPlaying,
            },
            start_block: self.start_block.as_deref(),
            link: self.view.link.map(|link| LinkQuality {
                delay_ms: link.delay_ms,
                ping_ms: link.ping_ms,
            }),
            notice: self.notice.as_ref().map(|notice| match notice {
                Notice::Desync(detail) => RoomNotice::Desync { detail },
                Notice::RunnerGone { title, detail } => RoomNotice::RunnerGone { title, detail },
                Notice::Refused(detail) => RoomNotice::Refused { detail },
            }),
        }
    }

    pub fn chat(&self) -> Vec<ChatLine<'_>> {
        self.view
            .chat
            .iter()
            .map(|line| ChatLine {
                author: line.author.as_deref().unwrap_or(""),
                text: &line.text,
            })
            .collect()
    }

    pub fn ports(&self) -> [CouchPort<'_>; 4] {
        Seat::ALL.map(|seat| {
            self.view
                .seated(seat)
                .map_or_else(CouchPort::default, |member| CouchPort {
                    occupant: if member.id == self.view.me {
                        PortOccupant::Local
                    } else {
                        PortOccupant::Remote
                    },
                    name: &member.name,
                    ready: member.rom == RomStatus::HasGame,
                    speaking: false,
                    ping_ms: member.ping_ms,
                })
        })
    }
}

fn notice(view: &RoomView, outcome: &MatchOutcome) -> Notice {
    match outcome {
        MatchOutcome::Refused(block) => Notice::Refused(view.explain(block)),
        MatchOutcome::Desync { poll, odd } => {
            let who = odd
                .as_ref()
                .map_or_else(|| "The games".to_owned(), |name| format!("{name}'s game"));
            Notice::Desync(format!(
                "{who} differed at input {poll}, so the match stopped. Everyone is still in \
                 the room."
            ))
        }
        MatchOutcome::RunnerGone {
            name,
            mine,
            seat,
            reason,
        } => {
            let whose = if *mine {
                "Your game".to_owned()
            } else {
                format!("{name}'s game")
            };
            let title = match reason {
                GoneReason::Closed => format!("{whose} closed"),
                GoneReason::Crashed => format!("{whose} stopped unexpectedly"),
                GoneReason::DidNotStart => format!("{whose} did not start"),
                GoneReason::LeftRoom => format!("{name} left the match"),
            };
            let detail = match (view.phase, seat) {
                (MatchPhase::Lobby, _) => "The match is over.".to_owned(),
                (_, Some(seat)) => format!("{seat} is idle until the next match."),
                (_, None) => "The match goes on.".to_owned(),
            };
            Notice::RunnerGone { title, detail }
        }
    }
}

/// `None` for commands that are not about the room itself.
pub fn room_command(command: &CouchCommand) -> Option<RoomCommand> {
    let seat = |port: &Option<u8>| port.and_then(Seat::from_number);
    Some(match command {
        CouchCommand::SendChat(text) => RoomCommand::Chat(ChatText::new(text)?),
        CouchCommand::SetPlayerName(name) => RoomCommand::SetName(MemberName::new(name)?),
        CouchCommand::RequestSeat { seat: port } => RoomCommand::RequestSeat(seat(port)),
        CouchCommand::AssignSeat { member, seat: port } => RoomCommand::AssignSeat {
            member: fn64_net::room::MemberId(*member),
            seat: seat(port),
        },
        CouchCommand::StartMatch => RoomCommand::StartMatch,
        CouchCommand::EndMatch => RoomCommand::EndMatch,
        CouchCommand::LeaveRoom => RoomCommand::LeaveRoom,
        _ => return None,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use fn64_net::room::{ChatEntry, MemberId, MemberView, RoomStatus, StartBlock};

    pub fn sample_view() -> RoomView {
        let member = |id: u8, name: &str, rom| MemberView {
            id: MemberId(id),
            name: name.into(),
            seat: Seat::from_number(id + 1),
            rom,
            ping_ms: (id > 0).then_some(40),
            playing: true,
        };
        RoomView {
            status: RoomStatus::Open,
            code: "ABC234".into(),
            invite: "fn64://room/ABC234".into(),
            members: vec![
                member(0, "Avery", RomStatus::HasGame),
                member(1, "Blake", RomStatus::MissingGame),
            ],
            chat: vec![
                ChatEntry {
                    author: Some("Blake".into()),
                    text: "hi".into(),
                },
                ChatEntry {
                    author: None,
                    text: "Blake joined.".into(),
                },
            ],
            start_block: Some(StartBlock::MissingGame {
                member: MemberId(1),
            }),
            ..RoomView::default()
        }
    }

    #[test]
    fn the_screen_names_the_member_who_blocks_the_start() {
        let screen = RoomScreen::new(Arc::new(sample_view()));
        let members = screen.members();
        let info = screen.info(&members);
        assert_eq!(info.start_block, Some("Blake does not have this game."));
        assert_eq!(info.members[1].game, MemberGame::Missing);
        assert!(info.members[0].me && info.members[0].host);
        let ports = screen.ports();
        assert_eq!(ports[0].occupant, PortOccupant::Local);
        assert_eq!(ports[1].occupant, PortOccupant::Remote);
        assert_eq!(ports[2].occupant, PortOccupant::Empty);
        assert_eq!(screen.chat()[1].author, "");
    }

    #[test]
    fn a_lost_runner_and_a_desync_each_say_what_happens_next() {
        let shown = |phase, outcome| {
            let screen = RoomScreen::new(Arc::new(RoomView {
                phase,
                outcome: Some(outcome),
                ..sample_view()
            }));
            match screen.info(&[]).notice.unwrap() {
                RoomNotice::RunnerGone { title, detail } => format!("{title}: {detail}"),
                RoomNotice::Desync { detail } | RoomNotice::Refused { detail } => detail.into(),
            }
        };
        let gone = |mine| MatchOutcome::RunnerGone {
            name: "Blake".into(),
            mine,
            seat: Seat::from_number(2),
            reason: GoneReason::Crashed,
        };
        assert_eq!(
            shown(MatchPhase::Playing, gone(false)),
            "Blake's game stopped unexpectedly: P2 is idle until the next match."
        );
        assert_eq!(
            shown(MatchPhase::Lobby, gone(true)),
            "Your game stopped unexpectedly: The match is over."
        );
        let desync = MatchOutcome::Desync {
            poll: 812,
            odd: Some("Blake".into()),
        };
        assert_eq!(
            shown(MatchPhase::Lobby, desync),
            "Blake's game differed at input 812, so the match stopped. Everyone is still in the room."
        );
    }

    #[test]
    fn room_commands_pass_and_others_stay_with_the_host() {
        assert_eq!(
            room_command(&CouchCommand::RequestSeat { seat: Some(3) }),
            Some(RoomCommand::RequestSeat(Seat::from_number(3)))
        );
        assert_eq!(room_command(&CouchCommand::SendChat("  ".into())), None);
        assert_eq!(room_command(&CouchCommand::CopyRoomLink), None);
        assert_eq!(room_command(&CouchCommand::OpenRomDialog), None);
    }
}
