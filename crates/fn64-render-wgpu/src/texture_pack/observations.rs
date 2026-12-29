//! Bounded session-local tile observation multimap for evidence-backed M3
//! texture pack conversion.
//!
//! Captures associations strictly from original N64 TMEM tile decodes BEFORE
//! any HD override substitution:
//! `(D, algorithm, version, foreign_id) -> set of (K, full_source_digest, width, height)`
//! as well as observed original tiles keyed by `(D, K)` for manual
//! dump-to-replacement pairing.
//!
//! Security & resource invariants:
//! - Opt-in (active when dumping/observation is enabled; zero always-on
//!   hot-path filesystem reads; never reads back rendered HD pixels).
//! - Hard caps: `MAX_TILE_OBSERVATIONS` (16,384) entries and
//!   `MAX_OBSERVATION_METADATA_BYTES` (8 MiB).
//! - Deduplicated by complete input so repeated frames do not consume budget.
//! - Any cap overflow or lost observation marks the
//!   store invalidated for automatic matching until reset/re-configured.

use std::collections::{BTreeMap, BTreeSet};
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::tmem::{TileBindingParams, TmemGpuProjection};

use super::decode_tile::decode_tmem_tile;
use super::rt64_v5::{compute_admitted_rt64_v5_hash, RT64_V5_HASH_VERSION};
use super::{DecodedTexture, RomSha256, TextureHash};

/// Hard cap on distinct recorded tile observations per session.
pub const MAX_TILE_OBSERVATIONS: usize = 16_384;

/// Hard cap on tracked observation metadata bytes per session (8 MiB).
pub const MAX_OBSERVATION_METADATA_BYTES: usize = 8 * 1024 * 1024;

/// Foreign texture identifier algorithm recorded in the observation multimap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ForeignHashAlgorithm {
    Rt64,
    Rice,
}

impl ForeignHashAlgorithm {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rt64 => "rt64",
            Self::Rice => "rice",
        }
    }
}

/// Complete foreign-side key scoped to one ROM image digest `D`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ForeignTileKey {
    pub rom_sha: RomSha256,
    pub algorithm: ForeignHashAlgorithm,
    pub version: u32,
    pub foreign_id: String,
}

impl ForeignTileKey {
    fn estimated_bytes(&self) -> usize {
        size_of::<Self>() + self.rom_sha.as_str().len() + self.foreign_id.len()
    }
}

/// Observed original N64 tile identity before any HD substitution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObservedOriginalTile {
    pub key: TextureHash,
    pub full_source_digest: [u8; 32],
    pub width: u32,
    pub height: u32,
}

impl ObservedOriginalTile {
    pub fn from_decoded(decoded: &DecodedTexture) -> Self {
        let full_source_digest = TextureHash::full_sha256_from_decoded(decoded);
        let key = TextureHash::from_full_sha256(full_source_digest);
        Self {
            key,
            full_source_digest,
            width: decoded.width(),
            height: decoded.height(),
        }
    }
}

/// Reason automatic foreign-hash matching is invalidated for the current
/// observation session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObservationInvalidation {
    ObservationCountOverflow { limit: usize },
    MetadataBudgetOverflow { limit_bytes: usize },
    DroppedObservation,
}

impl ObservationInvalidation {
    pub fn description(&self) -> String {
        match self {
            Self::ObservationCountOverflow { limit } => {
                format!("observation count exceeded {limit}-entry cap; automatic matching invalidated")
            }
            Self::MetadataBudgetOverflow { limit_bytes } => {
                format!(
                    "observation metadata exceeded {limit_bytes}-byte cap; automatic matching invalidated"
                )
            }
            Self::DroppedObservation => {
                "one or more tile observations were lost; automatic matching invalidated".into()
            }
        }
    }
}

/// Immutable point-in-time snapshot of session-local tile observations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TileObservationSnapshot {
    pub rom_sha: Option<RomSha256>,
    pub revision: u64,
    pub observation_count: usize,
    pub metadata_bytes: usize,
    pub invalidated: Option<ObservationInvalidation>,
    pub foreign_to_originals: BTreeMap<ForeignTileKey, BTreeSet<ObservedOriginalTile>>,
    pub originals_by_key: BTreeMap<(RomSha256, TextureHash), BTreeSet<ObservedOriginalTile>>,
}

impl TileObservationSnapshot {
    /// True iff this snapshot is bound to `rom_sha` and suffered neither
    /// overflow nor dropped observations.
    pub fn is_valid_for_automatic_matching(&self, rom_sha: &RomSha256) -> bool {
        self.rom_sha.as_ref() == Some(rom_sha) && self.invalidated.is_none()
    }

    /// Look up all observed original tiles associated with one foreign key
    /// under `rom_sha`.
    pub fn lookup_foreign(
        &self,
        rom_sha: &RomSha256,
        algorithm: ForeignHashAlgorithm,
        version: u32,
        foreign_id: &str,
    ) -> Option<&BTreeSet<ObservedOriginalTile>> {
        let key = ForeignTileKey {
            rom_sha: rom_sha.clone(),
            algorithm,
            version,
            foreign_id: foreign_id.to_owned(),
        };
        self.foreign_to_originals.get(&key)
    }

    /// Look up all observed original tiles with fn64 key `key` under `rom_sha`.
    pub fn lookup_observed_key(
        &self,
        rom_sha: &RomSha256,
        key: TextureHash,
    ) -> Option<&BTreeSet<ObservedOriginalTile>> {
        self.originals_by_key.get(&(rom_sha.clone(), key))
    }
}

struct ObservationInner {
    rom_sha: Option<RomSha256>,
    max_observations: usize,
    max_metadata_bytes: usize,
    observation_count: usize,
    metadata_bytes: usize,
    invalidated: Option<ObservationInvalidation>,
    foreign_to_originals: BTreeMap<ForeignTileKey, BTreeSet<ObservedOriginalTile>>,
    originals_by_key: BTreeMap<(RomSha256, TextureHash), BTreeSet<ObservedOriginalTile>>,
}

impl ObservationInner {
    fn new(max_observations: usize, max_metadata_bytes: usize) -> Self {
        Self {
            rom_sha: None,
            max_observations,
            max_metadata_bytes,
            observation_count: 0,
            metadata_bytes: 0,
            invalidated: None,
            foreign_to_originals: BTreeMap::new(),
            originals_by_key: BTreeMap::new(),
        }
    }

    fn reset_for_rom(&mut self, rom_sha: Option<RomSha256>) {
        self.rom_sha = rom_sha;
        self.observation_count = 0;
        self.metadata_bytes = 0;
        self.invalidated = None;
        self.foreign_to_originals.clear();
        self.originals_by_key.clear();
    }

    fn record_original_and_foreign(
        &mut self,
        rom_sha: &RomSha256,
        original: ObservedOriginalTile,
        foreign: Option<(ForeignHashAlgorithm, u32, String)>,
    ) -> bool {
        if self.rom_sha.as_ref() != Some(rom_sha) {
            return false;
        }
        let mut changed = false;

        // Track observed original by (D, K) for native observed-vs-unverified
        // reporting and explicit manual dump pairing.
        let by_key = (rom_sha.clone(), original.key);
        let already_has_original = self
            .originals_by_key
            .get(&by_key)
            .is_some_and(|set| set.contains(&original));
        if !already_has_original {
            let added_bytes = if self.originals_by_key.contains_key(&by_key) {
                size_of::<ObservedOriginalTile>()
            } else {
                size_of::<(RomSha256, TextureHash)>()
                    + rom_sha.as_str().len()
                    + size_of::<ObservedOriginalTile>()
            };
            if self.observation_count >= self.max_observations {
                self.invalidated
                    .get_or_insert(ObservationInvalidation::ObservationCountOverflow {
                        limit: self.max_observations,
                    });
                return true;
            }
            if self.metadata_bytes.saturating_add(added_bytes) > self.max_metadata_bytes {
                self.invalidated
                    .get_or_insert(ObservationInvalidation::MetadataBudgetOverflow {
                        limit_bytes: self.max_metadata_bytes,
                    });
                return true;
            }
            self.originals_by_key
                .entry(by_key)
                .or_default()
                .insert(original);
            self.observation_count += 1;
            self.metadata_bytes += added_bytes;
            changed = true;
        }

        if let Some((algorithm, version, foreign_id)) = foreign {
            let fkey = ForeignTileKey {
                rom_sha: rom_sha.clone(),
                algorithm,
                version,
                foreign_id,
            };
            let already_has_foreign = self
                .foreign_to_originals
                .get(&fkey)
                .is_some_and(|set| set.contains(&original));
            if !already_has_foreign {
                let added_bytes = if self.foreign_to_originals.contains_key(&fkey) {
                    size_of::<ObservedOriginalTile>()
                } else {
                    fkey.estimated_bytes() + size_of::<ObservedOriginalTile>()
                };
                if self.metadata_bytes.saturating_add(added_bytes) > self.max_metadata_bytes {
                    self.invalidated.get_or_insert(
                        ObservationInvalidation::MetadataBudgetOverflow {
                            limit_bytes: self.max_metadata_bytes,
                        },
                    );
                    return true;
                }
                self.foreign_to_originals
                    .entry(fkey)
                    .or_default()
                    .insert(original);
                self.metadata_bytes += added_bytes;
                changed = true;
            }
        }

        changed
    }
}

/// Thread-safe bounded session-local tile observation multimap.
pub struct TileObservationStore {
    revision: AtomicU64,
    inner: Mutex<ObservationInner>,
}

impl Default for TileObservationStore {
    fn default() -> Self {
        Self::with_limits(MAX_TILE_OBSERVATIONS, MAX_OBSERVATION_METADATA_BYTES)
    }
}

impl TileObservationStore {
    pub fn with_limits(max_observations: usize, max_metadata_bytes: usize) -> Self {
        Self {
            revision: AtomicU64::new(1),
            inner: Mutex::new(ObservationInner::new(max_observations, max_metadata_bytes)),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Bind or reset the session observation store for ROM digest `rom_sha`.
    pub fn set_rom_sha(&self, rom_sha: Option<RomSha256>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.rom_sha != rom_sha {
            inner.reset_for_rom(rom_sha);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Clear all observations and invalidation state for the active ROM.
    pub fn clear(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rom_sha = inner.rom_sha.clone();
        inner.reset_for_rom(rom_sha);
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    /// Only a lost observation invalidates matching. A full PNG queue after
    /// synchronous observation does not lose evidence.
    pub fn mark_observation_lost(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.invalidated.is_none() {
            inner.invalidated = Some(ObservationInvalidation::DroppedObservation);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Observe an original TMEM tile directly at binding time before any HD
    /// override substitution.
    ///
    /// Computes both the canonical decoded original identity `(K, full_digest, w, h)`
    /// (from the original tile) and, when admitted, the MIT RT64 v5 foreign
    /// hash from the exact same unclamped original `TileBindingParams` and TMEM
    /// bytes.
    pub fn observe_tmem_tile(&self, tmem: &TmemGpuProjection, original_tile: TileBindingParams) {
        let rom_sha = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.rom_sha.clone()
        };
        let Some(rom_sha) = rom_sha else {
            return;
        };

        // Decode using clamped tile for F1 key parity when presentation clamp
        // applies, while RT64 v5 strictly requires the unclamped original tile
        // and refuses if clamping would alter it.
        let clamped_tile = original_tile.with_presentation_row_stride_clamp();
        let Ok((decoded, _)) = decode_tmem_tile(tmem, clamped_tile) else {
            return;
        };
        self.record_decoded(&rom_sha, tmem, original_tile, &decoded);
    }

    /// Observe an already-decoded original tile together with its exact
    /// original unclamped `(tmem, original_tile)` binding before HD substitution.
    pub fn observe_decoded_with_tmem(
        &self,
        tmem: &TmemGpuProjection,
        original_tile: TileBindingParams,
        decoded: &DecodedTexture,
    ) {
        let rom_sha = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.rom_sha.clone()
        };
        let Some(rom_sha) = rom_sha else {
            return;
        };

        self.record_decoded(&rom_sha, tmem, original_tile, decoded);
    }

    fn record_decoded(
        &self,
        rom_sha: &RomSha256,
        tmem: &TmemGpuProjection,
        original_tile: TileBindingParams,
        decoded: &DecodedTexture,
    ) {
        let original = ObservedOriginalTile::from_decoded(decoded);
        let rt64_foreign = compute_admitted_rt64_v5_hash(tmem, original_tile)
            .ok()
            .filter(|h| (h.geometry.width, h.geometry.height) == (original.width, original.height))
            .map(|h| (ForeignHashAlgorithm::Rt64, RT64_V5_HASH_VERSION, h.to_hex()));

        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.record_original_and_foreign(rom_sha, original, rt64_foreign) {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Record an explicitly supplied local observation associating a foreign
    /// identifier (such as an externally verified Rice observation) with a
    /// verified original tile for `rom_sha`.
    pub fn record_local_foreign_observation(
        &self,
        rom_sha: &RomSha256,
        algorithm: ForeignHashAlgorithm,
        version: u32,
        foreign_id: String,
        original: ObservedOriginalTile,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.record_original_and_foreign(&rom_sha, original, Some((algorithm, version, foreign_id))) {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Snapshot current observations for read-only preview and join.
    pub fn snapshot(&self) -> TileObservationSnapshot {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        TileObservationSnapshot {
            rom_sha: inner.rom_sha.clone(),
            revision: self.revision.load(Ordering::Acquire),
            observation_count: inner.observation_count,
            metadata_bytes: inner.metadata_bytes,
            invalidated: inner.invalidated.clone(),
            foreign_to_originals: inner.foreign_to_originals.clone(),
            originals_by_key: inner.originals_by_key.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_rom(hex_char: char) -> RomSha256 {
        RomSha256::try_new(hex_char.to_string().repeat(64)).unwrap()
    }

    fn test_original(rgba: [u8; 4], w: u32, h: u32) -> ObservedOriginalTile {
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            pixels.extend_from_slice(&rgba);
        }
        let decoded = DecodedTexture::try_new(w, h, pixels).unwrap();
        ObservedOriginalTile::from_decoded(&decoded)
    }

    #[test]
    fn rt64_v5_odd_width_preserves_both_native_keys_and_refusals_stay_native() {
        let store = TileObservationStore::default();
        let rom = test_rom('e');
        store.set_rom_sha(Some(rom.clone()));
        let mut tmem = TmemGpuProjection {
            bytes: [0; 4096],
            validity_words: [u32::MAX; 128],
        };
        let tile = TileBindingParams {
            bound: 1,
            format: 4,
            high_s: 2 << 2,
            line_words: 1,
            ..TileBindingParams::unbound()
        };
        let id = compute_admitted_rt64_v5_hash(&tmem, tile).unwrap().to_hex();
        store.observe_tmem_tile(&tmem, tile);
        // v5 floors the byte count, but the reader decodes the third texel.
        tmem.bytes[1] = 0xf0;
        let (decoded, _) = decode_tmem_tile(&tmem, tile).unwrap();
        store.observe_decoded_with_tmem(&tmem, tile, &decoded);
        let rev = store.revision();
        store.observe_tmem_tile(&tmem, tile);
        assert_eq!(store.revision(), rev);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.originals_by_key.len(), 2);
        assert_eq!(
            snapshot
                .lookup_foreign(&rom, ForeignHashAlgorithm::Rt64, 5, &id)
                .unwrap()
                .len(),
            2
        );

        store.clear();
        let wrong_size = DecodedTexture::try_new(1, 1, vec![255; 4]).unwrap();
        store.observe_decoded_with_tmem(&tmem, tile, &wrong_size);
        store.observe_tmem_tile(
            &tmem,
            TileBindingParams {
                low_s: 3,
                high_s: 4,
                ..tile
            },
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.originals_by_key.len(), 2);
        assert!(snapshot.foreign_to_originals.is_empty());
    }

    #[test]
    fn deduplicates_identical_observations_and_tracks_revision() {
        let store = TileObservationStore::default();
        let rom = test_rom('a');
        store.set_rom_sha(Some(rom.clone()));
        let rev0 = store.revision();

        let orig = test_original([255, 0, 0, 255], 4, 2);
        store.record_local_foreign_observation(
            &rom,
            ForeignHashAlgorithm::Rt64,
            5,
            "0123456789abcdef".into(),
            orig,
        );
        let rev1 = store.revision();
        assert!(rev1 > rev0);

        // Exact duplicate must not consume budget or bump revision.
        store.record_local_foreign_observation(
            &rom,
            ForeignHashAlgorithm::Rt64,
            5,
            "0123456789abcdef".into(),
            orig,
        );
        assert_eq!(store.revision(), rev1);
        let snap = store.snapshot();
        assert!(snap.is_valid_for_automatic_matching(&rom));
        assert_eq!(snap.observation_count, 1);
    }

    #[test]
    fn overflow_and_lost_observation_invalidate_automatic_matching() {
        let rom = test_rom('b');
        let store = TileObservationStore::with_limits(1, MAX_OBSERVATION_METADATA_BYTES);
        store.set_rom_sha(Some(rom.clone()));

        let orig1 = test_original([255, 0, 0, 255], 2, 1);
        let orig2 = test_original([0, 255, 0, 255], 2, 1);
        store.record_local_foreign_observation(
            &rom,
            ForeignHashAlgorithm::Rt64,
            5,
            "0000000000000001".into(),
            orig1,
        );
        assert!(store.snapshot().is_valid_for_automatic_matching(&rom));

        // Second distinct tile exceeds cap of 1 unique observation.
        store.record_local_foreign_observation(
            &rom,
            ForeignHashAlgorithm::Rt64,
            5,
            "0000000000000002".into(),
            orig2,
        );
        let snap = store.snapshot();
        assert!(!snap.is_valid_for_automatic_matching(&rom));
        assert_eq!(
            snap.invalidated,
            Some(ObservationInvalidation::ObservationCountOverflow { limit: 1 })
        );

        let store2 = TileObservationStore::default();
        store2.set_rom_sha(Some(rom.clone()));
        store2.mark_observation_lost();
        assert_eq!(
            store2.snapshot().invalidated,
            Some(ObservationInvalidation::DroppedObservation)
        );
    }

    #[test]
    fn metadata_budget_overflow_invalidates_automatic_matching() {
        let rom = test_rom('c');
        let store = TileObservationStore::with_limits(MAX_TILE_OBSERVATIONS, 32);
        store.set_rom_sha(Some(rom.clone()));
        let orig = test_original([1, 2, 3, 255], 2, 1);
        store.record_local_foreign_observation(
            &rom,
            ForeignHashAlgorithm::Rt64,
            5,
            "0000000000000001".into(),
            orig,
        );
        let snap = store.snapshot();
        assert!(!snap.is_valid_for_automatic_matching(&rom));
        assert_eq!(
            snap.invalidated,
            Some(ObservationInvalidation::MetadataBudgetOverflow { limit_bytes: 32 })
        );
    }
}
