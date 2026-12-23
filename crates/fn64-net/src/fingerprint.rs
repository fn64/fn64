//! Semantic build fingerprint v2: what two builds must agree on to simulate
//! the same game, instead of which executable bytes they run.

use fn64_runtime::multiplayer::wire::{
    HandshakeConfig, SimulationPolicyDigest, NETPLAY_PROTOCOL_VERSION,
};
use fn64_runtime::TvType;
use sha2::{Digest, Sha256};

/// Bump whenever a change to fn64 moves guest-visible state or timing for the
/// same ROM, settings and inputs. Builds no longer compare executable bytes,
/// so this is the only handshake signal that two engines simulate differently;
/// a missed bump surfaces later as a digest desync.
pub const SIMULATION_PROTOCOL_VERSION: u16 = 1;

const LAYOUT_VERSION: u8 = 2;
const HEADER_LEN: usize = 4;

/// Cartridge save device the title manifest resolved to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SaveTypeMode {
    None = 0,
    Eeprom4k = 1,
    Eeprom16k = 2,
    SramBanked = 3,
    FlashRam = 4,
}

impl SaveTypeMode {
    const fn from_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            0 => Self::None,
            1 => Self::Eeprom4k,
            2 => Self::Eeprom16k,
            3 => Self::SramBanked,
            4 => Self::FlashRam,
            _ => return None,
        })
    }
}

/// Everything the fingerprint commits to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticIdentity {
    pub rom_sha256: [u8; 32],
    pub tv_type: TvType,
    pub save_type: SaveTypeMode,
    pub simulation_settings: SimulationPolicyDigest,
}

impl SemanticIdentity {
    pub fn fingerprint(&self) -> SemanticFingerprint {
        self.fingerprint_for(SIMULATION_PROTOCOL_VERSION)
    }

    pub(crate) fn fingerprint_for(&self, simulation_protocol: u16) -> SemanticFingerprint {
        let [low, high] = simulation_protocol.to_le_bytes();
        let header = [LAYOUT_VERSION, low, high, self.save_type as u8];
        // Every field has a fixed width, so concatenation is unambiguous.
        let mut hash = Sha256::new();
        hash.update(b"fn64-net-semantic-build-v2");
        hash.update(header);
        hash.update(NETPLAY_PROTOCOL_VERSION.to_le_bytes());
        hash.update(self.simulation_settings.as_bytes());
        hash.update([self.tv_type as u8]);
        hash.update(self.rom_sha256);
        let digest = hash.finalize();

        let mut bytes = [0; 32];
        bytes[..HEADER_LEN].copy_from_slice(&header);
        bytes[HEADER_LEN..].copy_from_slice(&digest[..32 - HEADER_LEN]);
        SemanticFingerprint(bytes)
    }
}

/// The 32 bytes carried in the handshake's runtime-build field: layout version
/// (`u8`), simulation protocol (`u16` LE), save type (`u8`), then 28 bytes of
/// SHA-256 over the identity. The clear header lets a peer name a mismatch
/// that no other handshake field carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticFingerprint([u8; 32]);

impl SemanticFingerprint {
    /// `None` when the bytes are not a v2 fingerprint.
    pub fn from_bytes(bytes: [u8; 32]) -> Option<Self> {
        (bytes[0] == LAYOUT_VERSION && SaveTypeMode::from_tag(bytes[3]).is_some())
            .then_some(Self(bytes))
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub const fn simulation_protocol(&self) -> u16 {
        u16::from_le_bytes([self.0[1], self.0[2]])
    }

    pub fn save_type(&self) -> SaveTypeMode {
        SaveTypeMode::from_tag(self.0[3]).expect("validated at construction")
    }

    /// Whether this fingerprint commits to the identity fields its own offer
    /// carries in the clear.
    pub fn commits_to(&self, offer: &HandshakeConfig) -> bool {
        let identity = SemanticIdentity {
            rom_sha256: offer.rom_sha256,
            tv_type: offer.tv_type,
            save_type: self.save_type(),
            simulation_settings: offer.simulation_policy,
        };
        identity.fingerprint_for(self.simulation_protocol()) == *self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> SemanticIdentity {
        SemanticIdentity {
            rom_sha256: [1; 32],
            tv_type: TvType::Ntsc,
            save_type: SaveTypeMode::SramBanked,
            simulation_settings: SimulationPolicyDigest::from_bytes([2; 32]),
        }
    }

    #[test]
    fn equal_identities_match_and_every_field_changes_the_fingerprint() {
        let base = identity().fingerprint();
        assert_eq!(base, identity().fingerprint());
        for other in [
            SemanticIdentity {
                rom_sha256: [9; 32],
                ..identity()
            },
            SemanticIdentity {
                tv_type: TvType::Pal,
                ..identity()
            },
            SemanticIdentity {
                save_type: SaveTypeMode::FlashRam,
                ..identity()
            },
            SemanticIdentity {
                simulation_settings: SimulationPolicyDigest::from_bytes([9; 32]),
                ..identity()
            },
        ] {
            assert_ne!(base, other.fingerprint(), "{other:?}");
        }
        assert_ne!(
            base,
            identity().fingerprint_for(SIMULATION_PROTOCOL_VERSION + 1)
        );
    }

    #[test]
    fn the_encoding_is_pinned_across_builds() {
        let bytes = *identity().fingerprint().as_bytes();
        assert_eq!(
            crate::hex(&bytes),
            "02010003d0191d03a9902742b22e0cfecb63ddc14c7b7b60dd5ef69528eb62ca"
        );
    }

    #[test]
    fn the_header_round_trips_and_foreign_layouts_are_refused() {
        let bytes = *identity().fingerprint().as_bytes();
        let parsed = SemanticFingerprint::from_bytes(bytes).unwrap();
        assert_eq!(parsed.simulation_protocol(), SIMULATION_PROTOCOL_VERSION);
        assert_eq!(parsed.save_type(), SaveTypeMode::SramBanked);
        for (offset, value) in [(0, 1), (3, 5)] {
            let mut foreign = bytes;
            foreign[offset] = value;
            assert_eq!(SemanticFingerprint::from_bytes(foreign), None);
        }
    }
}
