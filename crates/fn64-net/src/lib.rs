//! Session coordination above `fn64-runtime`'s two-party netplay protocol.
//!
//! A game runner speaks `FN64NP01` to one opposite peer on loopback. The
//! bridge stands in for that peer, so more peers can be added behind it
//! without changing the runner. [`TwoPartyBridge`] joins two runners on one
//! machine; [`room`] joins up to four machines through the relay, with one
//! app process per member supervising its own runner.

pub mod admission;
pub mod bridge;
pub mod fingerprint;
mod http_get;
pub mod loopback;
pub mod room;

pub use fn64_relay_local::AudioWaitFade;

pub use admission::{Admission, AdmissionGate, IdentityField, IdentityMismatch, PeerId};
pub use bridge::{BridgeStats, DigestTally, Outbound, TwoPartyBridge};
pub use fingerprint::{
    SaveTypeMode, SemanticFingerprint, SemanticIdentity, SimulationChangesTag,
    SIMULATION_PROTOCOL_VERSION,
};
pub use http_get::{
    https_get_bytes, https_get_stream_with_policy, https_get_with_policy, validate_https_url,
    validate_resource_url, validate_url_with_policy, HttpGetError, HttpPolicy,
};
pub use loopback::{BridgeOutcome, BridgeReport, LoopbackBridge, SeatAddresses};

pub fn parse_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != 2 * N || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}
