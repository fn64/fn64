//! Source 5 (`PlayObserved`): runtime-observed code page index and
//! hotness-ranked [`ObservedPlanV1`] artifact bound into build cache identity.
//!
//! This module is pure data + deterministic ranking/hashing (zero filesystem
//! I/O) so `fn64-abi`, `fn64-discover-core`, `fn64-discover`, and host tools
//! share one exact schema and digest algorithm.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::{DirectMappedSpan, GuestPc, TlbMappedSpan, RDRAM_LEN};

pub const OBSERVED_CODE_INDEX_SCHEMA_V1: &str = "fn64.observed-code-index.v1";
pub const OBSERVED_PLAN_SCHEMA_V1: &str = "fn64.observed-plan.v1";

pub const OBSERVED_PAGE_BYTES: u32 = 4096;
/// Low memory reserved for exception vectors and IPL3/OS globals.
pub const OBSERVED_PAGE0_OFFSET: u32 = 0x0400;
/// Sub-page length for physical page 0 (`[0x0400, 0x1000)` = 768 words).
pub const OBSERVED_PAGE0_BYTES: u32 = OBSERVED_PAGE_BYTES - OBSERVED_PAGE0_OFFSET;

/// Hard in-memory and on-disk page cap per ROM (4,096 * 4 KiB = 16 MiB max).
pub const MAX_OBSERVED_PAGES_IN_MEM: usize = 4_096;
/// A VA page with more distinct observed versions than this is treated as
/// volatile/self-modifying and excluded from observed compilation.
pub const MAX_VERSIONS_PER_VA_PAGE: u8 = 8;
/// Matches `overlay_banks::MAX_IMAGE_PAGES` when estimating contiguous
/// single-version image groups under `image_limit`.
pub const MAX_OBSERVED_IMAGE_PAGES: usize = 16;

/// Default incremental observed word budget (1 MiB of guest text).
pub const DEFAULT_OBSERVED_WORD_LIMIT: usize = 256 * 1024;
/// Default observed image limit.
pub const DEFAULT_OBSERVED_IMAGE_LIMIT: usize = 256;
/// Default minimum retired instructions for a cold page to be admitted (unless
/// it represents >= 0.01% of total dynamic instructions).
pub const DEFAULT_MIN_OBSERVED_PAGE_INSTRUCTIONS: u64 = 4_096;
/// Default cumulative hotness cutoff (995 = 99.5%) dropping long-tail pages.
pub const DEFAULT_HOTNESS_CUTOFF_PERMILLE: u16 = 995;
/// Minimum distinct executed words on a page to exclude 1-word trampoline stubs.
pub const DEFAULT_MIN_OBSERVED_EXECUTED_WORDS: u32 = 4;

const KSEG1_START: u32 = 0xa000_0000;
const KSEG1_RDRAM_END: u32 = KSEG1_START + RDRAM_LEN as u32;

/// Virtual address segment class of an observed dynamic page.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ObservedAddrSpace {
    DirectKseg0,
    DirectKseg1,
    MappedKuseg,
    MappedKseg2,
}

impl ObservedAddrSpace {
    /// Classify a `(va_start, pa_start, byte_len)` page or page-0 sub-page.
    /// Returns `None` for misaligned ranges, empty ranges, out-of-RDRAM physical
    /// addresses, or KSEG0/KSEG1 ranges whose physical backing contradicts
    /// direct mapping.
    pub fn classify(va_start: u32, pa_start: u32, byte_len: u32) -> Option<Self> {
        if byte_len == 0
            || !byte_len.is_multiple_of(4)
            || !va_start.is_multiple_of(4)
            || !pa_start.is_multiple_of(4)
        {
            return None;
        }
        let pa_end = pa_start.checked_add(byte_len)?;
        if pa_end > RDRAM_LEN as u32 {
            return None;
        }
        if DirectMappedSpan::from_backed(GuestPc::new(va_start), pa_start, byte_len).is_ok() {
            return Some(Self::DirectKseg0);
        }
        let va_end = va_start.checked_add(byte_len)?;
        if va_start >= KSEG1_START && va_end <= KSEG1_RDRAM_END && (va_start - KSEG1_START) == pa_start
        {
            return Some(Self::DirectKseg1);
        }
        if let Ok(tlb) = TlbMappedSpan::new(GuestPc::new(va_start), byte_len) {
            return Some(if tlb.is_kuseg() {
                Self::MappedKuseg
            } else {
                Self::MappedKseg2
            });
        }
        None
    }
}

/// Canonical big-endian snapshot of one observed dynamic page from a live run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedPageSnapshot {
    pub va_start: u32,
    pub pa_start: u32,
    pub byte_len: u32,
    pub addr_space: ObservedAddrSpace,
    pub page_sha256: [u8; 32],
    /// Big-endian guest bytes (`byte_len` bytes: 4,096 or 3,072 for page 0).
    pub bytes: Vec<u8>,
    pub executed_instructions: u64,
    pub executions: u64,
    pub admissions: u64,
    /// Bit `i` (0..1024) records that word `i` within the 4 KiB page executed.
    pub executed_word_bitmap: [u64; 16],
}

impl ObservedPageSnapshot {
    pub fn executed_words(&self) -> u32 {
        self.executed_word_bitmap
            .iter()
            .map(|word| word.count_ones())
            .sum()
    }

    pub fn page_sha256_hex(&self) -> String {
        hex_digest_bytes(&self.page_sha256)
    }
}

/// Complete in-memory observation snapshot drained or cloned from one session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObservedCodeSnapshot {
    pub pages: Vec<ObservedPageSnapshot>,
    pub volatile_va_pages: Vec<u32>,
    pub total_dynamic_instructions: u64,
    pub dropped_pages: u64,
}

impl ObservedCodeSnapshot {
    pub fn to_index(&self, rom_sha256: &str) -> ObservedCodeIndexV1 {
        let mut index = ObservedCodeIndexV1::new(rom_sha256);
        index.merge_snapshot(self);
        index
    }
}

/// Persisted metadata for one observed `(va_start, pa_start, byte_len, page_sha256)` page.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedPageRecord {
    pub va_start: u32,
    pub pa_start: u32,
    pub byte_len: u32,
    pub addr_space: ObservedAddrSpace,
    pub page_sha256: String,
    pub executed_instructions: u64,
    pub executions: u64,
    pub admissions: u64,
    pub executed_words: u32,
    pub sessions_seen: u32,
}

/// Persisted per-ROM observed code index (`observed/index.json`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedCodeIndexV1 {
    pub schema: String,
    pub rom_sha256: String,
    pub sessions_recorded: u32,
    pub total_dynamic_instructions: u64,
    pub volatile_va_pages: Vec<u32>,
    pub pages: Vec<ObservedPageRecord>,
}

impl ObservedCodeIndexV1 {
    pub fn new(rom_sha256: &str) -> Self {
        Self {
            schema: OBSERVED_CODE_INDEX_SCHEMA_V1.to_owned(),
            rom_sha256: rom_sha256.to_owned(),
            sessions_recorded: 0,
            total_dynamic_instructions: 0,
            volatile_va_pages: Vec::new(),
            pages: Vec::new(),
        }
    }

    /// Merge one session snapshot into this index, promoting pages with
    /// `> MAX_VERSIONS_PER_VA_PAGE` distinct hashes into `volatile_va_pages`
    /// and evicting lowest-instruction entries past `MAX_OBSERVED_PAGES_IN_MEM`.
    pub fn merge_snapshot(&mut self, snapshot: &ObservedCodeSnapshot) {
        self.sessions_recorded = self.sessions_recorded.saturating_add(1);
        self.total_dynamic_instructions = self
            .total_dynamic_instructions
            .saturating_add(snapshot.total_dynamic_instructions);

        let mut volatile: BTreeSet<u32> = self.volatile_va_pages.iter().copied().collect();
        volatile.extend(snapshot.volatile_va_pages.iter().copied());

        type PageKey = (u32, u32, u32, String);
        let mut by_key: BTreeMap<PageKey, ObservedPageRecord> = BTreeMap::new();
        for existing in self.pages.drain(..) {
            if volatile.contains(&existing.va_start) || volatile.contains(&(existing.va_start & !0xfff))
            {
                continue;
            }
            let key = (
                existing.va_start,
                existing.pa_start,
                existing.byte_len,
                existing.page_sha256.clone(),
            );
            by_key.insert(key, existing);
        }

        for page in &snapshot.pages {
            if volatile.contains(&page.va_start) || volatile.contains(&(page.va_start & !0xfff)) {
                continue;
            }
            let hex = page.page_sha256_hex();
            let key = (page.va_start, page.pa_start, page.byte_len, hex.clone());
            let exec_words = page.executed_words();
            by_key
                .entry(key)
                .and_modify(|record| {
                    record.executed_instructions = record
                        .executed_instructions
                        .saturating_add(page.executed_instructions);
                    record.executions = record.executions.saturating_add(page.executions);
                    record.admissions = record.admissions.saturating_add(page.admissions);
                    record.executed_words = record.executed_words.max(exec_words);
                    record.sessions_seen = record.sessions_seen.saturating_add(1);
                })
                .or_insert_with(|| ObservedPageRecord {
                    va_start: page.va_start,
                    pa_start: page.pa_start,
                    byte_len: page.byte_len,
                    addr_space: page.addr_space,
                    page_sha256: hex,
                    executed_instructions: page.executed_instructions,
                    executions: page.executions,
                    admissions: page.admissions,
                    executed_words: exec_words,
                    sessions_seen: 1,
                });
        }

        // Any VA page accumulating > MAX_VERSIONS_PER_VA_PAGE distinct snapshots
        // across sessions becomes volatile and is evicted.
        let mut versions_per_va: BTreeMap<u32, usize> = BTreeMap::new();
        for record in by_key.values() {
            *versions_per_va.entry(record.va_start).or_insert(0) += 1;
        }
        for (va_start, count) in versions_per_va {
            if count > usize::from(MAX_VERSIONS_PER_VA_PAGE) {
                volatile.insert(va_start);
            }
        }
        let mut pages: Vec<ObservedPageRecord> = by_key
            .into_values()
            .filter(|record| {
                !volatile.contains(&record.va_start) && !volatile.contains(&(record.va_start & !0xfff))
            })
            .collect();

        // Keep top MAX_OBSERVED_PAGES_IN_MEM by hotness when over the hard cap.
        if pages.len() > MAX_OBSERVED_PAGES_IN_MEM {
            pages.sort_by(|a, b| {
                (
                    Reverse(a.executed_instructions),
                    Reverse(a.executions),
                    a.va_start,
                    a.pa_start,
                    &a.page_sha256,
                )
                    .cmp(&(
                        Reverse(b.executed_instructions),
                        Reverse(b.executions),
                        b.va_start,
                        b.pa_start,
                        &b.page_sha256,
                    ))
            });
            pages.truncate(MAX_OBSERVED_PAGES_IN_MEM);
        }

        // Canonical address + digest order for deterministic serialization.
        pages.sort_by(|a, b| {
            (a.va_start, a.pa_start, a.byte_len, &a.page_sha256).cmp(&(
                b.va_start,
                b.pa_start,
                b.byte_len,
                &b.page_sha256,
            ))
        });
        self.pages = pages;
        self.volatile_va_pages = volatile.into_iter().collect();
    }
}

/// Caps and hotness thresholds used when building an [`ObservedPlanV1`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedPlanLimits {
    pub word_limit: usize,
    pub image_limit: usize,
    pub min_page_instructions: u64,
    /// Cumulative hotness cutoff in permille (`995` = 99.5%; `1000` disables tail cutoff).
    pub hotness_cutoff_permille: u16,
    pub min_executed_words: u32,
}

impl Default for ObservedPlanLimits {
    fn default() -> Self {
        Self {
            word_limit: DEFAULT_OBSERVED_WORD_LIMIT,
            image_limit: DEFAULT_OBSERVED_IMAGE_LIMIT,
            min_page_instructions: DEFAULT_MIN_OBSERVED_PAGE_INSTRUCTIONS,
            hotness_cutoff_permille: DEFAULT_HOTNESS_CUTOFF_PERMILLE,
            min_executed_words: DEFAULT_MIN_OBSERVED_EXECUTED_WORDS,
        }
    }
}

/// One selected direct-mapped KSEG0 page inside a hotness-ranked [`ObservedPlanV1`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedPlanPageV1 {
    pub va_start: u32,
    pub pa_start: u32,
    pub byte_len: u32,
    pub page_sha256: String,
    pub executed_instructions: u64,
    pub executions: u64,
    pub admissions: u64,
    pub executed_words: u32,
    /// True when `va_start` has >1 distinct observed versions (overlay slot).
    /// Multi-version pages are never merged with adjacent pages to prevent
    /// cross-generation Frankenstein images.
    pub multi_version: bool,
}

/// Diagnostics from building an [`ObservedPlanV1`] out of an [`ObservedCodeIndexV1`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedPlanBuildStats {
    pub not_direct_mapped: usize,
    pub volatile_pages: usize,
    pub cold_pages: usize,
    pub cold_tail_pages: usize,
    pub word_limit_dropped: usize,
    pub image_limit_dropped: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ObservedPlanError {
    #[error("observed schema mismatch: got {actual:?} (expected {expected:?})")]
    SchemaMismatch { expected: &'static str, actual: String },
    #[error("invalid SHA-256 hex digest {value:?}")]
    InvalidDigest { value: String },
    #[error("observed ROM digest {actual} does not match expected {expected}")]
    RomMismatch { expected: String, actual: String },
    #[error("observed plan page at {va_start:#010x} (pa {pa_start:#010x}, len {byte_len}) is not a valid direct-mapped KSEG0 page")]
    InvalidDirectMappedPage {
        va_start: u32,
        pa_start: u32,
        byte_len: u32,
    },
    #[error("observed plan contains duplicate page entry at {va_start:#010x} ({page_sha256})")]
    DuplicatePage { va_start: u32, page_sha256: String },
    #[error("observed plan words ({actual}) exceed declared word_limit ({limit})")]
    ExceedsWordLimit { actual: usize, limit: usize },
    #[error("observed plan digest mismatch: expected {expected}, got {actual}")]
    PlanDigestMismatch { expected: String, actual: String },
    #[error("invalid hotness cutoff permille {permille} (must be in 1..=1000)")]
    InvalidHotnessCutoff { permille: u16 },
}

/// Deterministic, hotness-ranked observed compilation plan (`observed/plan.json`).
///
/// Its [`Self::plan_sha256`] binds the ROM digest, caps, and exact selected
/// direct-mapped pages into `CacheIdentity::observed_plan_digest`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedPlanV1 {
    pub schema: String,
    pub rom_sha256: String,
    pub word_limit: usize,
    pub image_limit: usize,
    pub total_dynamic_instructions: u64,
    pub plan_sha256: String,
    pub pages: Vec<ObservedPlanPageV1>,
}

impl ObservedPlanV1 {
    /// Rank observed direct-mapped pages strictly by measured hotness and
    /// select the bounded top-N set under `limits`.
    pub fn from_index(
        index: &ObservedCodeIndexV1,
        limits: ObservedPlanLimits,
    ) -> Result<(Self, ObservedPlanBuildStats), ObservedPlanError> {
        if index.schema != OBSERVED_CODE_INDEX_SCHEMA_V1 {
            return Err(ObservedPlanError::SchemaMismatch {
                expected: OBSERVED_CODE_INDEX_SCHEMA_V1,
                actual: index.schema.clone(),
            });
        }
        if !is_sha256_hex(&index.rom_sha256) {
            return Err(ObservedPlanError::InvalidDigest {
                value: index.rom_sha256.clone(),
            });
        }
        if limits.hotness_cutoff_permille == 0 || limits.hotness_cutoff_permille > 1_000 {
            return Err(ObservedPlanError::InvalidHotnessCutoff {
                permille: limits.hotness_cutoff_permille,
            });
        }

        let volatile: BTreeSet<u32> = index.volatile_va_pages.iter().copied().collect();
        let mut versions_per_va: BTreeMap<u32, usize> = BTreeMap::new();
        for page in &index.pages {
            *versions_per_va.entry(page.va_start).or_insert(0) += 1;
        }

        let mut stats = ObservedPlanBuildStats::default();
        let mut eligible: Vec<ObservedPlanPageV1> = Vec::new();
        let mut seen_keys: BTreeSet<(u32, u32, u32, String)> = BTreeSet::new();

        for page in &index.pages {
            if !is_sha256_hex(&page.page_sha256) {
                return Err(ObservedPlanError::InvalidDigest {
                    value: page.page_sha256.clone(),
                });
            }
            if page.addr_space != ObservedAddrSpace::DirectKseg0
                || DirectMappedSpan::from_backed(
                    GuestPc::new(page.va_start),
                    page.pa_start,
                    page.byte_len,
                )
                .is_err()
                || page.byte_len > OBSERVED_PAGE_BYTES
            {
                stats.not_direct_mapped += 1;
                continue;
            }
            let versions = versions_per_va.get(&page.va_start).copied().unwrap_or(1);
            if volatile.contains(&page.va_start)
                || volatile.contains(&(page.va_start & !0xfff))
                || versions > usize::from(MAX_VERSIONS_PER_VA_PAGE)
            {
                stats.volatile_pages += 1;
                continue;
            }
            let hot_enough = page.executed_instructions >= limits.min_page_instructions
                || (index.total_dynamic_instructions > 0
                    && u128::from(page.executed_instructions) * 10_000
                        >= u128::from(index.total_dynamic_instructions));
            if page.executed_words < limits.min_executed_words || page.admissions == 0 || !hot_enough
            {
                stats.cold_pages += 1;
                continue;
            }
            if !seen_keys.insert((
                page.va_start,
                page.pa_start,
                page.byte_len,
                page.page_sha256.clone(),
            )) {
                continue;
            }
            eligible.push(ObservedPlanPageV1 {
                va_start: page.va_start,
                pa_start: page.pa_start,
                byte_len: page.byte_len,
                page_sha256: page.page_sha256.clone(),
                executed_instructions: page.executed_instructions,
                executions: page.executions,
                admissions: page.admissions,
                executed_words: page.executed_words,
                multi_version: versions > 1,
            });
        }

        // Strict hotness-first total order.
        eligible.sort_by(|a, b| {
            (
                Reverse(a.executed_instructions),
                Reverse(a.executions),
                a.va_start,
                a.pa_start,
                &a.page_sha256,
            )
                .cmp(&(
                    Reverse(b.executed_instructions),
                    Reverse(b.executions),
                    b.va_start,
                    b.pa_start,
                    &b.page_sha256,
                ))
        });

        let total_eligible_hot: u128 = eligible
            .iter()
            .map(|p| u128::from(p.executed_instructions))
            .sum();

        let mut selected: Vec<ObservedPlanPageV1> = Vec::new();
        let mut accepted_words: usize = 0;
        let mut accepted_hot: u128 = 0;

        for page in eligible {
            if accepted_hot > 0
                && limits.hotness_cutoff_permille < 1_000
                && accepted_hot * 1_000
                    >= total_eligible_hot * u128::from(limits.hotness_cutoff_permille)
            {
                stats.cold_tail_pages += 1;
                continue;
            }
            let page_words = (page.byte_len / 4) as usize;
            if accepted_words + page_words > limits.word_limit {
                stats.word_limit_dropped += 1;
                continue;
            }
            if estimate_merged_image_count(&selected, &page) > limits.image_limit {
                stats.image_limit_dropped += 1;
                continue;
            }
            accepted_words += page_words;
            accepted_hot += u128::from(page.executed_instructions);
            selected.push(page);
        }

        let mut plan = Self {
            schema: OBSERVED_PLAN_SCHEMA_V1.to_owned(),
            rom_sha256: index.rom_sha256.clone(),
            word_limit: limits.word_limit,
            image_limit: limits.image_limit,
            total_dynamic_instructions: index.total_dynamic_instructions,
            plan_sha256: String::new(),
            pages: selected,
        };
        plan.plan_sha256 = plan.compute_plan_sha256();
        Ok((plan, stats))
    }

    /// Deterministic SHA-256 over the plan identity, limits, and selected pages.
    ///
    /// Notice this deliberately excludes raw hit counts (`executed_instructions`,
    /// `executions`, `admissions`) once the top-N selected set is fixed, so two
    /// sessions that select the exact same pages keep a warm build cache.
    pub fn compute_plan_sha256(&self) -> String {
        let mut hasher = Sha256::new();
        update_len_prefixed(&mut hasher, b"fn64.observed-plan-identity.v1");
        update_len_prefixed(&mut hasher, self.schema.as_bytes());
        update_len_prefixed(&mut hasher, self.rom_sha256.as_bytes());
        hasher.update((self.word_limit as u64).to_be_bytes());
        hasher.update((self.image_limit as u64).to_be_bytes());
        let mut canonical: Vec<&ObservedPlanPageV1> = self.pages.iter().collect();
        canonical.sort_by(|a, b| {
            (a.va_start, a.pa_start, a.byte_len, &a.page_sha256, a.multi_version).cmp(&(
                b.va_start,
                b.pa_start,
                b.byte_len,
                &b.page_sha256,
                b.multi_version,
            ))
        });
        hasher.update((canonical.len() as u64).to_be_bytes());
        for page in canonical {
            hasher.update(page.va_start.to_be_bytes());
            hasher.update(page.pa_start.to_be_bytes());
            hasher.update(page.byte_len.to_be_bytes());
            update_len_prefixed(&mut hasher, page.page_sha256.as_bytes());
            hasher.update([u8::from(page.multi_version)]);
        }
        hex_digest_bytes(&hasher.finalize().into())
    }

    /// Validate schema, ROM binding, page spans, caps, and plan digest.
    pub fn validate(&self, expected_rom_sha256: &str) -> Result<(), ObservedPlanError> {
        if self.schema != OBSERVED_PLAN_SCHEMA_V1 {
            return Err(ObservedPlanError::SchemaMismatch {
                expected: OBSERVED_PLAN_SCHEMA_V1,
                actual: self.schema.clone(),
            });
        }
        if !is_sha256_hex(&self.rom_sha256) {
            return Err(ObservedPlanError::InvalidDigest {
                value: self.rom_sha256.clone(),
            });
        }
        if self.rom_sha256 != expected_rom_sha256 {
            return Err(ObservedPlanError::RomMismatch {
                expected: expected_rom_sha256.to_owned(),
                actual: self.rom_sha256.clone(),
            });
        }
        let mut total_words = 0usize;
        let mut seen: BTreeSet<(u32, u32, u32, &str)> = BTreeSet::new();
        for page in &self.pages {
            if !is_sha256_hex(&page.page_sha256) {
                return Err(ObservedPlanError::InvalidDigest {
                    value: page.page_sha256.clone(),
                });
            }
            if page.byte_len > OBSERVED_PAGE_BYTES
                || DirectMappedSpan::from_backed(
                    GuestPc::new(page.va_start),
                    page.pa_start,
                    page.byte_len,
                )
                .is_err()
            {
                return Err(ObservedPlanError::InvalidDirectMappedPage {
                    va_start: page.va_start,
                    pa_start: page.pa_start,
                    byte_len: page.byte_len,
                });
            }
            if !seen.insert((page.va_start, page.pa_start, page.byte_len, &page.page_sha256)) {
                return Err(ObservedPlanError::DuplicatePage {
                    va_start: page.va_start,
                    page_sha256: page.page_sha256.clone(),
                });
            }
            total_words += (page.byte_len / 4) as usize;
        }
        if total_words > self.word_limit {
            return Err(ObservedPlanError::ExceedsWordLimit {
                actual: total_words,
                limit: self.word_limit,
            });
        }
        let expected = self.compute_plan_sha256();
        if self.plan_sha256 != expected {
            return Err(ObservedPlanError::PlanDigestMismatch {
                expected,
                actual: self.plan_sha256.clone(),
            });
        }
        Ok(())
    }

    pub fn total_words(&self) -> usize {
        self.pages.iter().map(|p| (p.byte_len / 4) as usize).sum()
    }
}

/// Count how many merged images `selected` + `candidate` would form under the
/// Anti-Frankenstein rule (multi-version pages stay 1-page images; single-version
/// 4 KiB pages merge contiguously up to `MAX_OBSERVED_IMAGE_PAGES`).
fn estimate_merged_image_count(
    selected: &[ObservedPlanPageV1],
    candidate: &ObservedPlanPageV1,
) -> usize {
    let mut multi_count = usize::from(candidate.multi_version);
    let mut single: Vec<(u32, u32)> = Vec::with_capacity(selected.len() + 1);
    for page in selected {
        if page.multi_version {
            multi_count += 1;
        } else {
            single.push((page.va_start, page.byte_len));
        }
    }
    if !candidate.multi_version {
        single.push((candidate.va_start, candidate.byte_len));
    }
    single.sort_unstable();
    let mut single_images = 0usize;
    let mut run_end: Option<u32> = None;
    let mut run_pages = 0usize;
    for (va_start, byte_len) in single {
        let can_extend = run_end == Some(va_start)
            && byte_len == OBSERVED_PAGE_BYTES
            && run_pages > 0
            && run_pages < MAX_OBSERVED_IMAGE_PAGES;
        if can_extend {
            run_end = Some(va_start + byte_len);
            run_pages += 1;
        } else {
            single_images += 1;
            run_end = if byte_len == OBSERVED_PAGE_BYTES {
                Some(va_start + byte_len)
            } else {
                None
            };
            run_pages = usize::from(byte_len == OBSERVED_PAGE_BYTES);
        }
    }
    multi_count + single_images
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn hex_digest_bytes(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rom_sha() -> String {
        "a".repeat(64)
    }

    fn page_snapshot(va: u32, pa: u32, fill: u8, instrs: u64) -> ObservedPageSnapshot {
        let byte_len = if pa == OBSERVED_PAGE0_OFFSET {
            OBSERVED_PAGE0_BYTES
        } else {
            OBSERVED_PAGE_BYTES
        };
        let bytes = vec![fill; byte_len as usize];
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let addr_space = ObservedAddrSpace::classify(va, pa, byte_len).unwrap();
        let mut bitmap = [0u64; 16];
        bitmap[0] = 0b1111_1111; // 8 executed words
        ObservedPageSnapshot {
            va_start: va,
            pa_start: pa,
            byte_len,
            addr_space,
            page_sha256: digest,
            bytes,
            executed_instructions: instrs,
            executions: instrs / 4 + 1,
            admissions: 1,
            executed_word_bitmap: bitmap,
        }
    }

    #[test]
    fn addr_space_classification_enforces_segments_and_backing() {
        assert_eq!(
            ObservedAddrSpace::classify(0x8020_0000, 0x0020_0000, 4096),
            Some(ObservedAddrSpace::DirectKseg0)
        );
        assert_eq!(
            ObservedAddrSpace::classify(0x8000_0400, 0x0000_0400, OBSERVED_PAGE0_BYTES),
            Some(ObservedAddrSpace::DirectKseg0)
        );
        assert_eq!(
            ObservedAddrSpace::classify(0xa020_0000, 0x0020_0000, 4096),
            Some(ObservedAddrSpace::DirectKseg1)
        );
        assert_eq!(
            ObservedAddrSpace::classify(0x0040_0000, 0x0020_0000, 4096),
            Some(ObservedAddrSpace::MappedKuseg)
        );
        assert_eq!(
            ObservedAddrSpace::classify(0xc000_1000, 0x0020_0000, 4096),
            Some(ObservedAddrSpace::MappedKseg2)
        );
        // Mismatched physical backing on KSEG0/KSEG1 is rejected.
        assert_eq!(ObservedAddrSpace::classify(0x8020_0000, 0x0030_0000, 4096), None);
        assert_eq!(ObservedAddrSpace::classify(0xa020_0000, 0x0030_0000, 4096), None);
        // Past RDRAM end is rejected.
        assert_eq!(
            ObservedAddrSpace::classify(0x8080_0000, 0x0080_0000, 4096),
            None
        );
    }

    #[test]
    fn merge_promotes_churning_va_pages_to_volatile_and_accumulates_hits() {
        let mut index = ObservedCodeIndexV1::new(&rom_sha());
        for v in 0..=MAX_VERSIONS_PER_VA_PAGE {
            let snap = ObservedCodeSnapshot {
                pages: vec![
                    page_snapshot(0x8020_0000, 0x0020_0000, v, 10_000),
                    page_snapshot(0x8021_0000, 0x0021_0000, 0x42, 5_000),
                ],
                volatile_va_pages: Vec::new(),
                total_dynamic_instructions: 15_000,
                dropped_pages: 0,
            };
            index.merge_snapshot(&snap);
        }
        assert!(index.volatile_va_pages.contains(&0x8020_0000));
        assert_eq!(index.pages.len(), 1);
        assert_eq!(index.pages[0].va_start, 0x8021_0000);
        assert_eq!(
            index.pages[0].executed_instructions,
            5_000 * u64::from(MAX_VERSIONS_PER_VA_PAGE + 1)
        );
        assert_eq!(
            index.pages[0].sessions_seen,
            u32::from(MAX_VERSIONS_PER_VA_PAGE + 1)
        );
    }

    #[test]
    fn plan_ranks_by_hotness_applies_cutoff_and_caps_and_binds_digest() {
        let mut index = ObservedCodeIndexV1::new(&rom_sha());
        let snap = ObservedCodeSnapshot {
            pages: vec![
                page_snapshot(0x8020_0000, 0x0020_0000, 1, 1_000_000),
                page_snapshot(0x8022_0000, 0x0022_0000, 2, 500_000),
                // Cold tail (< 0.5% remaining once top 2 cover 99.67%).
                page_snapshot(0x8024_0000, 0x0024_0000, 3, 5_000),
                // Below min_page_instructions and < 0.01% of total.
                page_snapshot(0x8026_0000, 0x0026_0000, 4, 100),
                // KUSEG page: excluded as not_direct_mapped in Phase 1.
                page_snapshot(0x0040_0000, 0x0028_0000, 5, 900_000),
            ],
            volatile_va_pages: Vec::new(),
            total_dynamic_instructions: 2_405_100,
            dropped_pages: 0,
        };
        index.merge_snapshot(&snap);

        let limits = ObservedPlanLimits::default();
        let (plan, stats) = ObservedPlanV1::from_index(&index, limits).unwrap();
        assert_eq!(stats.not_direct_mapped, 1);
        assert_eq!(stats.cold_pages, 1);
        assert_eq!(stats.cold_tail_pages, 1);
        assert_eq!(plan.pages.len(), 2);
        assert_eq!(plan.pages[0].va_start, 0x8020_0000);
        assert_eq!(plan.pages[1].va_start, 0x8022_0000);
        plan.validate(&rom_sha()).unwrap();

        // Tighter word cap drops the second page and changes plan_sha256.
        let tight = ObservedPlanLimits {
            word_limit: 1024,
            ..limits
        };
        let (plan_tight, tight_stats) = ObservedPlanV1::from_index(&index, tight).unwrap();
        assert_eq!(plan_tight.pages.len(), 1);
        assert_eq!(plan_tight.pages[0].va_start, 0x8020_0000);
        assert_eq!(tight_stats.word_limit_dropped, 2);
        assert_ne!(plan.plan_sha256, plan_tight.plan_sha256);

        // Tighter image cap drops disjoint pages.
        let one_img = ObservedPlanLimits {
            image_limit: 1,
            ..limits
        };
        let (plan_one_img, img_stats) = ObservedPlanV1::from_index(&index, one_img).unwrap();
        assert_eq!(plan_one_img.pages.len(), 1);
        assert_eq!(img_stats.image_limit_dropped, 2);
        assert_ne!(plan.plan_sha256, plan_one_img.plan_sha256);

        // Tampering with plan_sha256 fails validation.
        let mut tampered = plan.clone();
        tampered.plan_sha256 = "0".repeat(64);
        assert!(matches!(
            tampered.validate(&rom_sha()),
            Err(ObservedPlanError::PlanDigestMismatch { .. })
        ));
    }

    #[test]
    fn multi_version_pages_are_flagged_and_never_merged_under_image_limit() {
        let mut index = ObservedCodeIndexV1::new(&rom_sha());
        let snap = ObservedCodeSnapshot {
            pages: vec![
                page_snapshot(0x8020_0000, 0x0020_0000, 0xaa, 100_000),
                page_snapshot(0x8020_0000, 0x0020_0000, 0xbb, 90_000),
                page_snapshot(0x8020_1000, 0x0020_1000, 0xcc, 80_000),
            ],
            volatile_va_pages: Vec::new(),
            total_dynamic_instructions: 270_000,
            dropped_pages: 0,
        };
        index.merge_snapshot(&snap);
        let (plan, _) = ObservedPlanV1::from_index(
            &index,
            ObservedPlanLimits {
                hotness_cutoff_permille: 1_000,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(plan.pages.len(), 3);
        assert!(plan.pages[0].multi_version);
        assert!(plan.pages[1].multi_version);
        assert!(!plan.pages[2].multi_version);

        // With image_limit = 2, only the two hottest versions fit (no merging across them).
        let (capped, stats) = ObservedPlanV1::from_index(
            &index,
            ObservedPlanLimits {
                image_limit: 2,
                hotness_cutoff_permille: 1_000,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(capped.pages.len(), 2);
        assert_eq!(stats.image_limit_dropped, 1);
    }
}
