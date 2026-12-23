//! `fn64-relay-local`: Rust mirror of `infra/fn64-relay`, unified WS/LAN
//! lockstep transport, Stage 5 lockstep coordinator, and fault-injecting proxy.

pub mod fault_proxy;
pub mod server;
pub mod session;
pub mod stream;
pub mod transport;
pub mod ws;

pub use fault_proxy::{FaultProfile, FaultProxy};
pub use server::{
    is_valid_room_code, normalize_ip_bucket, LocalRelayServer, ManualClock, RelayClock,
    RelayConfig, RelayMetrics, SystemClock, DEFAULT_IDLE_ROOM_TTL, DEFAULT_MAX_CONNS_PER_IP,
    DEFAULT_MAX_FAILED_JOINS, DEFAULT_MAX_MSGS_PER_SEC, DEFAULT_MAX_PAYLOAD_BYTES, DEFAULT_MAX_PEERS_PER_ROOM,
    DEFAULT_MAX_ROOMS,
};
pub use session::{
    AudioWaitFade, DesyncReplayExport, LockstepNetplaySession, NetplayEnvelope,
    NetplayPolicyInputs, NetplaySessionError,
};
pub use transport::{
    DirectLanTransport, NetplayTransport, RelayEvent, RoomCredentials, RoomEntry, TransportError,
    WsRelayTransport,
};
