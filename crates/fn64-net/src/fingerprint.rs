//! Semantic build fingerprint v3: what two builds must agree on to simulate
//! the same game, instead of which executable bytes they run.

use fn64_runtime::multiplayer::wire::{
    HandshakeConfig, SimulationPolicyDigest, NETPLAY_PROTOCOL_VERSION, SIMULATION_CHANGES,
};
use fn64_runtime::TvType;
use sha2::{Digest, Sha256};

pub use fn64_runtime::multiplayer::wire::SIMULATION_PROTOCOL_VERSION;

const LAYOUT_VERSION: u8 = 3;
const CHANGES_AT: usize = 4;
const HEADER_LEN: usize = CHANGES_AT + 8;

/// Names a set of simulation changes. The protocol version only counts them,
/// and two branches with one change each count alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimulationChangesTag([u8; 8]);

impl SimulationChangesTag {
    /// This build's.
    pub fn current() -> Self {
        Self::of(SIMULATION_CHANGES)
    }

    /// The first 8 bytes of a SHA-256 over the ids in byte order.
    pub fn of(ids: &[&str]) -> Self {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        let mut hash = Sha256::new();
        hash.update(b"fn64-net-simulation-changes-v1");
        for id in ids {
            // An id is a file name, so it cannot hold the separator.
            hash.update([0]);
            hash.update(id.as_bytes());
        }
        let digest = hash.finalize();
        Self(std::array::from_fn(|i| digest[i]))
    }
}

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
        self.fingerprint_for(SIMULATION_PROTOCOL_VERSION, SimulationChangesTag::current())
    }

    pub(crate) fn fingerprint_for(
        &self,
        simulation_protocol: u16,
        changes: SimulationChangesTag,
    ) -> SemanticFingerprint {
        let [low, high] = simulation_protocol.to_le_bytes();
        let mut header = [0; HEADER_LEN];
        header[..CHANGES_AT].copy_from_slice(&[LAYOUT_VERSION, low, high, self.save_type as u8]);
        header[CHANGES_AT..].copy_from_slice(&changes.0);
        // Every field has a fixed width, so concatenation is unambiguous.
        let mut hash = Sha256::new();
        hash.update(b"fn64-net-semantic-build-v3");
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
/// (`u8`), simulation protocol (`u16` LE), save type (`u8`), simulation changes
/// tag (8 bytes), then 20 bytes of SHA-256 over the identity. The clear header
/// lets a peer name a mismatch that no other handshake field carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticFingerprint([u8; 32]);

impl SemanticFingerprint {
    /// `None` when the bytes are not a v3 fingerprint.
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

    pub fn simulation_changes(&self) -> SimulationChangesTag {
        SimulationChangesTag(std::array::from_fn(|i| self.0[CHANGES_AT + i]))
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
        identity.fingerprint_for(self.simulation_protocol(), self.simulation_changes()) == *self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_runtime::multiplayer::wire::simulation_protocol_version;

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
            identity().fingerprint_for(
                SIMULATION_PROTOCOL_VERSION + 1,
                SimulationChangesTag::current()
            )
        );
    }

    #[test]
    fn equally_many_but_different_changes_do_not_match() {
        let build = |ids: &[&str]| {
            identity().fingerprint_for(
                simulation_protocol_version(ids.len()),
                SimulationChangesTag::of(ids),
            )
        };
        let left = build(&["100-first", "101-left"]);
        let right = build(&["100-first", "102-right"]);
        assert_eq!(left.simulation_protocol(), right.simulation_protocol());
        assert_ne!(left, right);
        assert_ne!(left.simulation_changes(), right.simulation_changes());
        // The order in which a build lists them says nothing.
        assert_eq!(left, build(&["101-left", "100-first"]));
        // Neither half of a merge matches the merge.
        let merged = build(&["100-first", "101-left", "102-right"]);
        assert!(merged != left && merged != right);
        // Ids do not run together.
        assert_ne!(build(&["1-a", "2-b"]), build(&["1-a2", "-b"]));
    }

    #[test]
    fn the_encoding_is_pinned_across_builds() {
        // Fixed inputs: a simulation change must not touch this test.
        let changes = SimulationChangesTag::of(&["100-first", "99-second"]);
        let bytes = *identity().fingerprint_for(45, changes).as_bytes();
        let (header, digest) = bytes.split_at(HEADER_LEN);
        assert_eq!(crate::hex(header), "032d0003bfdc5b54242421eb");
        assert_eq!(
            crate::hex(digest),
            "303b88e65a9a843de842e981c861b69ae4cc1aa1"
        );
    }

    #[test]
    fn the_header_round_trips_and_foreign_layouts_are_refused() {
        let bytes = *identity().fingerprint().as_bytes();
        let parsed = SemanticFingerprint::from_bytes(bytes).unwrap();
        assert_eq!(parsed.simulation_protocol(), SIMULATION_PROTOCOL_VERSION);
        assert_eq!(parsed.save_type(), SaveTypeMode::SramBanked);
        assert_eq!(parsed.simulation_changes(), SimulationChangesTag::current());
        for (offset, value) in [(0, 2), (3, 5)] {
            let mut foreign = bytes;
            foreign[offset] = value;
            assert_eq!(SemanticFingerprint::from_bytes(foreign), None);
        }
    }
}
