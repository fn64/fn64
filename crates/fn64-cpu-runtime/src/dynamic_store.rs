//! Strongly-typed `DynamicUnitStore` seam and flat-slab basic-block storage
//! (`SlabDynamicUnitStore`) for dynamic mapped execution.
//!
//! All boundary parameters use semantic newtypes (`GuestVAddr`,
//! `PhysicalWordAddr`, `BlockKey64`, `UnitIndex`, `AdmissionDisposition`) so
//! virtual addresses, physical word addresses, hash domains, and slab indices
//! cannot be accidentally swapped.

use std::collections::HashMap;
use std::num::NonZeroUsize;

use crate::decoder::Instruction;
use crate::execution::{BankId, GuestPc};
use crate::fetch::DynamicMappedUnitIdentityV1;
use crate::runtime::CodePageStamp;
use crate::MAX_DYNAMIC_BLOCK_INSTRUCTIONS;

/// Direct-mapped L1 slot count for physical-address dynamic block lookup.
pub(crate) const DYNAMIC_BLOCK_L1_SLOTS: usize = 16_384;

/// Strongly-typed 32-bit guest virtual address at the dynamic-stepping seam.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GuestVAddr(u32);

impl GuestVAddr {
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn from_guest_pc(pc: GuestPc) -> Self {
        Self(pc.get())
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    pub const fn to_guest_pc(self) -> GuestPc {
        GuestPc::new(self.0)
    }

    pub const fn wrapping_add_bytes(self, bytes: u32) -> Self {
        Self(self.0.wrapping_add(bytes))
    }

    pub const fn page_offset(self) -> u32 {
        self.0 & 0x0fff
    }
}

/// Strongly-typed word-aligned physical address of a fetched MIPS instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhysicalWordAddr(u32);

impl PhysicalWordAddr {
    pub const fn try_new(raw: u32) -> Option<Self> {
        if raw & 3 == 0 {
            Some(Self(raw))
        } else {
            None
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    pub(crate) const fn l1_slot(self) -> usize {
        ((self.0 >> 2) as usize) & (DYNAMIC_BLOCK_L1_SLOTS - 1)
    }
}

/// Fast deterministic non-cryptographic 64-bit hash key identifying one exact
/// `(semantics_identity, [(pa, word), ...])` dynamic unit or basic block.
///
/// Replaces per-miss `Sha256` on the dynamic execution hot path while
/// preserving full 100% live-word verification on every cache hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockKey64(u64);

impl BlockKey64 {
    const DOMAIN_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

    /// Computes a deterministic 64-bit block key from the linked semantics
    /// identity and the sequence of `(PhysicalWordAddr, word)` instructions.
    pub fn from_words(semantics_identity: &[u8; 32], words: &[(PhysicalWordAddr, u32)]) -> Self {
        let mut h = Self::DOMAIN_SEED ^ (words.len() as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        for chunk in semantics_identity.chunks_exact(8) {
            let lane = u64::from_be_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            h = mix64(h ^ lane);
        }
        for &(pa, word) in words {
            let pair = (u64::from(pa.get()) << 32) | u64::from(word);
            h = mix64(h ^ pair);
        }
        Self(mix64(h))
    }

    /// Expands this 64-bit key into a deterministic 256-bit
    /// [`DynamicMappedUnitIdentityV1`] using four independent splitmix64 lanes.
    pub fn into_unit_identity(self) -> DynamicMappedUnitIdentityV1 {
        let l0 = mix64(self.0 ^ 0x243f_6a88_85a3_08d3);
        let l1 = mix64(self.0.wrapping_add(0x9e37_79b9_7f4a_7c15) ^ 0x1319_8a2e_0370_7344);
        let l2 = mix64(self.0.wrapping_add(0x3c6e_f372_fe94_f82a) ^ 0xa409_3822_299f_31d0);
        let l3 = mix64(self.0.wrapping_add(0xda46_6d2c_7d3f_743f) ^ 0x082e_fa98_ec4e_6c89);
        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&l0.to_be_bytes());
        out[8..16].copy_from_slice(&l1.to_be_bytes());
        out[16..24].copy_from_slice(&l2.to_be_bytes());
        out[24..32].copy_from_slice(&l3.to_be_bytes());
        DynamicMappedUnitIdentityV1(out)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[inline]
const fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Strongly-typed dense slab index into a [`DynamicUnitStore`]. It names a
/// block only until the store is next cleared, then another block may hold it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnitIndex(u32);

impl UnitIndex {
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Whether a dynamic unit/block lookup admitted a brand-new slab entry,
/// reused an existing one, or admitted nothing because a delay slot could not be
/// fetched: a 1-instruction budget checkpoints before the branch, and a branch
/// that annuls the slot goes on without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionDisposition {
    NewlyAdmitted,
    Reused,
    UnadmittedCheckpoint,
    UnadmittedAnnul,
}

impl AdmissionDisposition {
    pub const fn is_newly_admitted(self) -> bool {
        matches!(self, Self::NewlyAdmitted)
    }
}

/// Whether a decoded basic block terminates with a 2-instruction control
/// transfer + delay-slot pair or straight-line instructions only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockTerminatorKind {
    StraightOnly,
    BranchWithDelaySlot,
}

/// One pre-decoded instruction stored contiguously inside [`SlabDynamicUnitStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedDynamicInstr {
    pub pa: PhysicalWordAddr,
    pub word: u32,
    pub instr: Instruction,
    /// [`crate::semantic::is_register_only`] of `instr`.
    pub(crate) register_only: bool,
}

impl DecodedDynamicInstr {
    pub(crate) fn new(pa: PhysicalWordAddr, word: u32, instr: Instruction) -> Self {
        Self { pa, word, instr, register_only: crate::semantic::is_register_only(instr) }
    }
}

/// Zero-copy view of one admitted basic block in a [`DynamicUnitStore`].
#[derive(Clone, Copy, Debug)]
pub struct DynamicBasicBlockRef<'a> {
    pub index: UnitIndex,
    pub key: BlockKey64,
    pub bank: BankId,
    pub identity: DynamicMappedUnitIdentityV1,
    pub instrs: &'a [DecodedDynamicInstr],
    pub terminator: BlockTerminatorKind,
    /// `static_stalls[k]`: [`crate::cpi`] static stall of `instrs[..=k]`.
    pub static_stalls: &'a [u32],
    /// The I-cache lines the block fetches, in order.
    pub icache_lines: &'a [crate::cpi::ICacheLine],
    /// `lines_spanned[k]`: how many of `icache_lines` `instrs[..=k]` fetch.
    pub lines_spanned: &'a [u8],
}

/// Compact execution-only view of a pre-decoded dynamic basic block, omitting
/// `index`, `key`, and the 32-byte `identity` that block execution never reads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DynamicExecBlockRef<'a> {
    pub bank: BankId,
    pub instrs: &'a [DecodedDynamicInstr],
    pub terminator: BlockTerminatorKind,
    pub static_stalls: &'a [u32],
    pub icache_lines: &'a [crate::cpi::ICacheLine],
    pub lines_spanned: &'a [u8],
}

impl<'a> DynamicExecBlockRef<'a> {
    #[inline(always)]
    pub(crate) fn turn(&self, entry: GuestPc) -> crate::cpi::TurnStart<'a> {
        crate::cpi::TurnStart::block(entry.get(), self.icache_lines, self.lines_spanned)
    }
}

impl<'a> DynamicBasicBlockRef<'a> {
    #[inline(always)]
    pub(crate) fn as_exec_ref(&self) -> DynamicExecBlockRef<'a> {
        DynamicExecBlockRef {
            bank: self.bank,
            instrs: self.instrs,
            terminator: self.terminator,
            static_stalls: self.static_stalls,
            icache_lines: self.icache_lines,
            lines_spanned: self.lines_spanned,
        }
    }

    /// The turn that enters the block at `entry`.
    pub(crate) fn turn(&self, entry: GuestPc) -> crate::cpi::TurnStart<'a> {
        crate::cpi::TurnStart::block(entry.get(), self.icache_lines, self.lines_spanned)
    }

    /// How many instructions from `entry` on end within `room` cycles.
    /// `incoming` is the interlock of the first with the word before the block.
    pub(crate) fn fitting(&self, entry: u32, incoming: u32, room: u32) -> u32 {
        use crate::cpi::{fetch_is_uncached, ICACHE_MISS_CYCLES, UNCACHED_FETCH_EXTRA_CYCLES};
        let len = self.instrs.len() as u32;
        let uncached = fetch_is_uncached(entry);
        // Most blocks fit even if every line has to be fetched.
        let slowest_fetch = if uncached {
            len * UNCACHED_FETCH_EXTRA_CYCLES
        } else {
            self.icache_lines.len() as u32 * ICACHE_MISS_CYCLES
        };
        let stalls = incoming + self.static_stalls[self.static_stalls.len() - 1];
        if len + stalls + slowest_fetch <= room {
            return len;
        }
        let (mut fetch, mut lines) = (0, 0);
        let mut fitting = 0;
        for (&stalls, &spanned) in self.static_stalls.iter().zip(self.lines_spanned) {
            if uncached {
                fetch += UNCACHED_FETCH_EXTRA_CYCLES;
            } else {
                // The lines of one block never displace each other: a block and
                // its slot span less than the cache.
                while lines < usize::from(spanned) {
                    let va = entry.wrapping_add(crate::cpi::ICACHE_LINE_BYTES * lines as u32);
                    fetch += crate::cpi::line_cost(va, self.icache_lines[lines]);
                    lines += 1;
                }
            }
            if fitting + 1 + incoming + stalls + fetch > room {
                break;
            }
            fitting += 1;
        }
        fitting
    }
}

/// Identifies one state of the static program and its precompiled generations.
/// While it is unchanged, `stop_before_pc` and `reserved_by_static_program`
/// must answer the same for the same argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticCatalogRevision(u64);

impl StaticCatalogRevision {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }
}

/// The static catalog answers a block was admitted under. The entry PC is part
/// of it because KSEG0, KSEG1 and TLB aliases share one block. `static_source_bank`
/// is `Some(bank)` only when the caller's source bank belongs to the static
/// catalog (which could prefer that bank on overlapping virtual spans); any
/// dynamic source bank canonicalizes to `None` so callers from different dynamic
/// blocks share the same admission proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StaticAdmission {
    pub(crate) pc: GuestPc,
    pub(crate) static_source_bank: Option<BankId>,
    pub(crate) revision: StaticCatalogRevision,
}

/// A slab key covers executed words only. These additional facts explain why
/// decoding stopped, and can change even when an L2 lookup finds the same key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockEnd {
    IncludedPair,
    Terminator,
    Limit,
    Page,
    StaticEntry,
    ExcludedPair(u32),
    MissingInstruction,
    MissingDelay(u32),
}

/// Slow admissions after rejecting a cached block for the same physical
/// entry, by its previous end. Cold slots and L1 collisions are excluded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct DynamicReadmissions {
    pub included_pair: u64,
    pub terminator: u64,
    pub limit: u64,
    pub page: u64,
    pub static_entry: u64,
    pub excluded_pair: u64,
    pub missing_instruction: u64,
    pub missing_delay: u64,
}

thread_local! {
    static READMISSIONS: std::cell::Cell<DynamicReadmissions> = Default::default();
}

/// Drain this emulation thread's counts since the last sample.
pub fn take_dynamic_readmissions() -> DynamicReadmissions {
    READMISSIONS.take()
}

impl BlockEnd {
    #[cold]
    pub(crate) fn record_readmission(self) {
        READMISSIONS.with(|cell| {
            let mut counts = cell.get();
            let counter = match self {
                Self::IncludedPair => &mut counts.included_pair,
                Self::Terminator => &mut counts.terminator,
                Self::Limit => &mut counts.limit,
                Self::Page => &mut counts.page,
                Self::StaticEntry => &mut counts.static_entry,
                Self::ExcludedPair(_) => &mut counts.excluded_pair,
                Self::MissingInstruction => &mut counts.missing_instruction,
                Self::MissingDelay(_) => &mut counts.missing_delay,
            };
            *counter += 1;
            cell.set(counts);
        });
    }
}

/// What was last proven about one block, and the state it was proven in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlockValidation {
    pub(crate) admission: Option<StaticAdmission>,
    pub(crate) words: Option<CodePageStamp>,
    pub(crate) page_content_gen: u64,
    pub(crate) reverse_endian: bool,
}

#[derive(Clone, Copy, Debug)]
struct SlabBlockHeader {
    key: BlockKey64,
    bank: BankId,
    identity: DynamicMappedUnitIdentityV1,
    slab_offset: u32,
    len: u8,
    terminator: BlockTerminatorKind,
    line_offset: u32,
    line_len: u8,
}

/// Strongly-typed storage seam for decoded dynamic basic blocks.
pub trait DynamicUnitStore {
    /// Direct-mapped L1 probe by entry physical word address.
    fn lookup_l1(&self, pa0: PhysicalWordAddr) -> Option<UnitIndex>;

    /// Updates the L1 cache slot for `pa0` to point to `index`.
    fn promote_l1(&mut self, pa0: PhysicalWordAddr, index: UnitIndex);

    /// L2 probe by exact 64-bit block key.
    fn lookup_by_key(&self, key: BlockKey64) -> Option<UnitIndex>;

    /// Zero-copy fetch of the decoded block at `index`.
    fn get(&self, index: UnitIndex) -> Option<DynamicBasicBlockRef<'_>>;

    /// Inserts one new decoded basic block into flat slab storage.
    fn insert(
        &mut self,
        key: BlockKey64,
        bank: BankId,
        identity: DynamicMappedUnitIdentityV1,
        instrs: &[DecodedDynamicInstr],
        terminator: BlockTerminatorKind,
    ) -> Option<UnitIndex>;

    /// Forgets every block and everything proven about it, keeping the
    /// allocations. Every [`UnitIndex`] issued before is void.
    fn clear(&mut self);

    /// Number of stored basic blocks.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Maximum stored basic block capacity.
    fn capacity(&self) -> usize;
}

/// Flat-slab [`DynamicUnitStore`] storing all decoded instructions in one
/// contiguous `Vec<DecodedDynamicInstr>` with a direct-mapped L1 index and
/// `BlockKey64` L2 map.
pub struct SlabDynamicUnitStore {
    instr_slab: Vec<DecodedDynamicInstr>,
    stall_slab: Vec<u32>,
    span_slab: Vec<u8>,
    line_slab: Vec<crate::cpi::ICacheLine>,
    headers: Vec<SlabBlockHeader>,
    validations: Vec<Option<(BlockValidation, BlockEnd)>>,
    l1_by_pa0: Box<[Option<UnitIndex>; DYNAMIC_BLOCK_L1_SLOTS]>,
    l2_by_key: HashMap<BlockKey64, UnitIndex>,
    capacity: NonZeroUsize,
}

impl SlabDynamicUnitStore {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            instr_slab: Vec::new(),
            stall_slab: Vec::new(),
            span_slab: Vec::new(),
            line_slab: Vec::new(),
            headers: Vec::new(),
            validations: Vec::new(),
            l1_by_pa0: vec![None; DYNAMIC_BLOCK_L1_SLOTS]
                .into_boxed_slice()
                .try_into()
                .expect("dynamic block L1 slot table length"),
            l2_by_key: HashMap::new(),
            capacity,
        }
    }

    #[inline(always)]
    pub(crate) fn validation(&self, index: UnitIndex) -> (BlockValidation, BlockEnd) {
        self.validations[index.as_usize()].expect("admitted block has a decode boundary")
    }

    /// Lightweight `(first_pa, byte_len)` check without constructing a full
    /// [`DynamicBasicBlockRef`] (which copies the 32-byte unit identity).
    #[inline(always)]
    pub(crate) fn block_span_header(&self, index: UnitIndex) -> Option<(PhysicalWordAddr, u32)> {
        let header = self.headers.get(index.as_usize())?;
        let first_pa = self.instr_slab[header.slab_offset as usize].pa;
        Some((first_pa, 4 * u32::from(header.len)))
    }

    /// Compact execution-only view of one admitted block, avoiding copying
    /// `key`/`identity` on every dynamic basic block transition.
    #[inline(always)]
    pub(crate) fn get_exec(&self, index: UnitIndex) -> Option<DynamicExecBlockRef<'_>> {
        let header = self.headers.get(index.as_usize())?;
        let start = header.slab_offset as usize;
        let end = start + header.len as usize;
        let lines = header.line_offset as usize;
        Some(DynamicExecBlockRef {
            bank: header.bank,
            instrs: &self.instr_slab[start..end],
            terminator: header.terminator,
            static_stalls: &self.stall_slab[start..end],
            lines_spanned: &self.span_slab[start..end],
            icache_lines: &self.line_slab[lines..lines + header.line_len as usize],
        })
    }

    #[inline]
    pub(crate) fn set_validation(
        &mut self,
        index: UnitIndex,
        validation: BlockValidation,
        end: BlockEnd,
    ) {
        self.validations[index.as_usize()] = Some((validation, end));
    }

    /// Total pre-decoded instructions stored across all basic blocks in the slab.
    pub fn slab_instruction_len(&self) -> usize {
        self.instr_slab.len()
    }
}

impl DynamicUnitStore for SlabDynamicUnitStore {
    #[inline(always)]
    fn lookup_l1(&self, pa0: PhysicalWordAddr) -> Option<UnitIndex> {
        self.l1_by_pa0[pa0.l1_slot()]
    }

    #[inline]
    fn promote_l1(&mut self, pa0: PhysicalWordAddr, index: UnitIndex) {
        self.l1_by_pa0[pa0.l1_slot()] = Some(index);
    }

    #[inline]
    fn lookup_by_key(&self, key: BlockKey64) -> Option<UnitIndex> {
        self.l2_by_key.get(&key).copied()
    }

    #[inline(always)]
    fn get(&self, index: UnitIndex) -> Option<DynamicBasicBlockRef<'_>> {
        let header = *self.headers.get(index.as_usize())?;
        let start = header.slab_offset as usize;
        let end = start + header.len as usize;
        let lines = header.line_offset as usize;
        Some(DynamicBasicBlockRef {
            index,
            key: header.key,
            bank: header.bank,
            identity: header.identity,
            instrs: &self.instr_slab[start..end],
            terminator: header.terminator,
            static_stalls: &self.stall_slab[start..end],
            lines_spanned: &self.span_slab[start..end],
            icache_lines: &self.line_slab[lines..lines + header.line_len as usize],
        })
    }

    fn insert(
        &mut self,
        key: BlockKey64,
        bank: BankId,
        identity: DynamicMappedUnitIdentityV1,
        instrs: &[DecodedDynamicInstr],
        terminator: BlockTerminatorKind,
    ) -> Option<UnitIndex> {
        if instrs.is_empty() || instrs.len() > MAX_DYNAMIC_BLOCK_INSTRUCTIONS {
            return None;
        }
        if self.headers.len() >= self.capacity.get() {
            return None;
        }
        let slab_offset = u32::try_from(self.instr_slab.len()).ok()?;
        let index = UnitIndex::new(u32::try_from(self.headers.len()).ok()?);
        let (lines, spanned) = crate::cpi::block_lines(instrs.iter().map(|item| item.pa.get()));
        let line_offset = u32::try_from(self.line_slab.len()).ok()?;
        let line_len = u8::try_from(lines.len()).ok()?;
        self.instr_slab.extend_from_slice(instrs);
        self.stall_slab
            .extend(crate::cpi::cumulative_static_stalls(instrs.iter().map(|item| item.word)));
        self.headers.push(SlabBlockHeader {
            key,
            bank,
            identity,
            slab_offset,
            len: instrs.len() as u8,
            terminator,
            line_offset,
            line_len,
        });
        self.validations.push(None);
        self.line_slab.extend(lines);
        self.span_slab.extend(spanned);
        self.l2_by_key.insert(key, index);
        self.l1_by_pa0[instrs[0].pa.l1_slot()] = Some(index);
        Some(index)
    }

    fn clear(&mut self) {
        // Destructured so a new field cannot be left holding a dead index.
        let Self {
            instr_slab,
            stall_slab,
            span_slab,
            line_slab,
            headers,
            validations,
            l1_by_pa0,
            l2_by_key,
            capacity: _,
        } = self;
        instr_slab.clear();
        stall_slab.clear();
        span_slab.clear();
        line_slab.clear();
        headers.clear();
        validations.clear();
        l1_by_pa0.fill(None);
        l2_by_key.clear();
    }

    fn len(&self) -> usize {
        self.headers.len()
    }

    fn capacity(&self) -> usize {
        self.capacity.get()
    }
}
