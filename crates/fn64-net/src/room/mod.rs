//! Four-seat rooms: membership, chat and matches over the relay.
//!
//! ```text
//! game runner ── FN64NP01/UDP ──┐
//!   Couch Drawer ─ RoomLink/TCP ─ app: RoomClient ── relay ── other apps
//! ```
//!
//! Each member's app owns the relay connection, so a runner can crash without
//! taking the room or its chat along. [`RoomService`] holds every rule and
//! does no I/O; [`RoomClient`] runs it against the relay, one runner process
//! at a time, and publishes a [`RoomView`].
//!
//! No message can carry a ROM, a patch, generated code or an asset. The only
//! bulk payload is a [`BootSave`], whose length must be a cartridge save or
//! Controller Pak size.

mod cheats;
mod client;
mod crypto;
mod invite;
mod link;
mod lobby;
mod lockstep;
mod message;
mod runner;
mod service;
mod speculation;
mod view;
mod voice;

pub use cheats::{HostSyncedCheats, OnlineCheatsPolicy, MAX_SYNCED_CHEAT_BYTES};
pub use client::{GameHost, RoomClient, RoomConfig, RoomSupervisor, RoomTarget};
pub use crypto::{CryptoError, CryptoEvent, ENVELOPE_MAGIC, PREVIOUS_EPOCH_GRACE, RoomCipher};
pub use invite::Invite;
pub use link::RoomLinkClient;
pub use lobby::{
    classify_lobby_rooms, fetch_public_rooms, match_rooms_to_library, parse_lobby_list_response,
    unlist_public_room, upsert_public_room, LibraryMatchStatus, LobbyError, LobbyFilter,
    LobbyListing, PublicListingMeta, DEFAULT_LOBBY_TTL_MS, LOBBY_HEARTBEAT_INTERVAL,
    PUBLIC_HOST_NAME_LIMIT, PUBLIC_REGION_LIMIT,
};
pub use lockstep::{Lockstep, StateReport};
pub use message::{
    BootSave, CHAT_CHAR_LIMIT, ChatText, ControlMessage, GameRef, GameTitle, GoneReason, Hex,
    MAX_CONTROL_BYTES, MatchFrame, MatchId, MatchPlan, MatchPlayer, MemberId, MemberName,
    MessageError, ROOM_PROTOCOL_VERSION, RomStatus, RoomMessage, SaveKind, Seat,
};
pub use runner::RunnerSpec;
pub use service::{
    Output, RoomCommand, RoomService, RunnerExit, STALL_EVICT_LIMIT, STALL_GRACE,
};
pub use speculation::{
    Progress, ROLLBACK_CAPABILITY_VERSION, SeatLog, Speculation, SpeculativeEngine, Stall, Stats,
    Step, MAX_SPECULATIVE_FIELDS,
};
pub use view::{
    ChatEntry, LinkStats, MatchOutcome, MatchPhase, MemberView, PeerView, RoomStatus, RoomView,
    StallAttribution, StartBlock,
};
pub use voice::{
    IMA_ADPCM_16K_MONO_PAYLOAD_BYTES, MAX_VOICE_PAYLOAD_BYTES, NoopVoiceHost,
    RELAY_VOICE_SAFE_BUDGET_PER_SEC, RelayRateBudget, VOICE_FLAG_END_OF_TALKSPURT,
    VOICE_MAX_PACKETS_PER_SEC, VoiceCodecId, VoiceCommand, VoiceFrame, VoiceHost, VoiceMode,
    VoicePeerView, VoiceView,
};
