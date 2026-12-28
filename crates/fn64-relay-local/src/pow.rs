//! Non-interactive SHA-256 proof-of-work for room creation (`GET /challenge` + `X-Fn64-Pow`).
//!
//! Mirrors `infra/fn64-relay/src/pow.ts` byte-for-byte so `fn64-relay-local`,
//! `infra/fn64-relay`, and `WsRelayTransport` stay wire-identical.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::time::Duration;

/// Local relay defaults to PoW off so LAN and test loops stay instant unless opted in.
pub const DEFAULT_CREATE_POW_BITS: u8 = 0;
/// Hard ceiling matching `infra/fn64-relay/src/pow.ts`.
pub const MAX_POW_BITS: u8 = 24;
/// Lifetime of an issued challenge nonce before it expires.
pub const POW_CHALLENGE_TTL: Duration = Duration::from_secs(120);
/// Cap on outstanding challenges per IP bucket to bound memory/storage.
pub const MAX_PENDING_CHALLENGES_PER_IP: usize = 8;

/// JSON body returned by `GET /challenge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowChallenge {
    pub bits: u8,
    pub challenge: String,
    pub expires_in_ms: u64,
}

/// Parse `<32-char lowercase hex challenge>:<1..=32 hex nonce>` from `X-Fn64-Pow`.
pub fn parse_pow_header(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim();
    let (challenge, nonce) = trimmed.split_once(':')?;
    if nonce.contains(':') {
        return None;
    }
    if !is_valid_challenge_hex(challenge) || !is_valid_nonce_hex(nonce) {
        return None;
    }
    Some((challenge, nonce))
}

fn is_valid_challenge_hex(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_nonce_hex(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Number of leading zero bits in a big-endian SHA-256 digest.
pub fn count_leading_zero_bits(digest: &[u8; 32]) -> u32 {
    let mut total = 0u32;
    for &byte in digest {
        if byte == 0 {
            total += 8;
        } else {
            total += byte.leading_zeros();
            break;
        }
    }
    total
}

/// Verify `SHA-256("<challenge>:<nonce>")` has at least `bits` leading zero bits.
pub fn verify_pow_hash(challenge: &str, nonce: &str, bits: u8) -> bool {
    if bits == 0 {
        return true;
    }
    if bits > MAX_POW_BITS || !is_valid_challenge_hex(challenge) || !is_valid_nonce_hex(nonce) {
        return false;
    }
    let mut hasher = Sha256::new();
    hasher.update(challenge.as_bytes());
    hasher.update(b":");
    hasher.update(nonce.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    count_leading_zero_bits(&digest) >= u32::from(bits)
}

/// Solve a PoW challenge and return the full `X-Fn64-Pow` header value (`<challenge>:<nonce>`).
pub fn solve_pow(challenge: &str, bits: u8) -> String {
    if bits == 0 {
        return format!("{challenge}:0");
    }
    let target = u32::from(bits.min(MAX_POW_BITS));
    let mut base = Sha256::new();
    base.update(challenge.as_bytes());
    base.update(b":");

    let mut nonce_buf = String::with_capacity(16);
    for nonce in 0u64.. {
        nonce_buf.clear();
        let _ = write!(&mut nonce_buf, "{nonce:x}");
        let mut hasher = base.clone();
        hasher.update(nonce_buf.as_bytes());
        let digest: [u8; 32] = hasher.finalize().into();
        if count_leading_zero_bits(&digest) >= target {
            return format!("{challenge}:{nonce_buf}");
        }
    }
    unreachable!("u64 nonce space never exhausts for <= 24 bits");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_zero_bits_and_pow_round_trip() {
        let mut d = [0xFFu8; 32];
        d[0] = 0x00;
        d[1] = 0x00;
        d[2] = 0x80;
        assert_eq!(count_leading_zero_bits(&d), 16);
        d[1] = 0x0F;
        assert_eq!(count_leading_zero_bits(&d), 12);

        let challenge = "0123456789abcdef0123456789abcdef";
        for bits in [0u8, 8, 12, 16] {
            let header = solve_pow(challenge, bits);
            let (parsed_c, parsed_n) = parse_pow_header(&header).expect("valid header");
            assert_eq!(parsed_c, challenge);
            assert!(verify_pow_hash(parsed_c, parsed_n, bits));
        }

        assert_eq!(parse_pow_header("short:1"), None);
        assert_eq!(parse_pow_header(&format!("{challenge}:")), None);
        assert_eq!(parse_pow_header(&format!("{challenge}:1:2")), None);
        assert_eq!(parse_pow_header(&format!("{challenge}:xyz")), None);
    }
}
