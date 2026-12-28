//! `fn64-relay-local`: Rust mirror of `infra/fn64-relay`, unified WS/LAN
//! lockstep transport, Stage 5 lockstep coordinator, and fault-injecting proxy.

pub mod fault_proxy;
pub mod lobby;
pub mod pow;
pub mod server;
pub mod session;
pub mod stream;
pub mod transport;
pub mod ws;

pub use fault_proxy::{FaultProfile, FaultProxy};
pub use lobby::{
    is_valid_sha256_hex, sanitize_host_name, sanitize_region, LobbyListEnvelope,
    LobbyListingRecord, LobbyQuery, LobbyUpsertPayload, DEFAULT_LOBBY_LISTING_TTL,
    DEFAULT_MAX_LOBBY_ENTRIES, DEFAULT_MAX_LOBBY_LISTINGS_PER_IP,
    DEFAULT_MAX_LOBBY_MUTATIONS_PER_WINDOW, DEFAULT_MAX_LOBBY_QUERIES_PER_WINDOW,
    LOBBY_MUTATION_WINDOW, LOBBY_QUERY_WINDOW, MAX_HOST_NAME_CHARS, MAX_LOBBY_BODY_BYTES,
    MAX_REGION_CHARS, MIN_UNCHANGED_HEARTBEAT_REWRITE,
};
pub use pow::{
    count_leading_zero_bits, parse_pow_header, solve_pow, verify_pow_hash, PowChallenge,
    DEFAULT_CREATE_POW_BITS, MAX_PENDING_CHALLENGES_PER_IP, MAX_POW_BITS, POW_CHALLENGE_TTL,
};
pub use server::{
    is_valid_room_code, normalize_ip_bucket, LocalRelayServer, ManualClock, RelayClock,
    RelayConfig, RelayMetrics, SystemClock, CREATE_WINDOW, CTRL_BAN_PEER, CTRL_KICK_PEER,
    CTRL_MAGIC, CTRL_REMOVED, DEFAULT_IDLE_ROOM_TTL, DEFAULT_MAX_CHALLENGES_PER_WINDOW,
    DEFAULT_MAX_CONNS_PER_IP, DEFAULT_MAX_CREATES_PER_WINDOW, DEFAULT_MAX_FAILED_JOINS,
    DEFAULT_MAX_MSGS_PER_SEC, DEFAULT_MAX_PAYLOAD_BYTES, DEFAULT_MAX_PEERS_PER_ROOM,
    DEFAULT_MAX_ROOMS, FAILED_JOIN_WINDOW, REMOVAL_BANNED, REMOVAL_KICKED, WS_CLOSE_BANNED,
    WS_CLOSE_KICKED,
};
pub use session::{
    AudioWaitFade, DesyncReplayExport, LockstepNetplaySession, NetplayEnvelope,
    NetplayPolicyInputs, NetplaySessionError,
};
pub use transport::{
    relay_http_request, DirectLanTransport, NetplayTransport, RelayEvent, RemovalReason,
    RoomCredentials, RoomEntry, TransportError, WsRelayTransport,
};
