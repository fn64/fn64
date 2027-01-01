//! The bytes in the VR4300's caches, for a run that asked for them (#1160).
//!
//! Play has none: RDRAM holds what every line would. A session with exact
//! caches runs every word through [`crate::step`], which hands the semantic
//! kernel a [`CachedBus`] in place of [`Rdram`]. RDRAM then stays what the bus
//! sees. DMA, the RSP and the RDP read and write it past the caches, as on
//! hardware, and a dirty line reaches it only when it is written back.
//!
//! UM p.274: the data cache has 8 KiB, direct-mapped, in 16-byte lines indexed by
//! VA[12:4] and tagged with PA[31:12]. The instruction cache has 16 KiB in
//! 32-byte lines; [`crate::cpi`] keeps its tags for every run, and only its bytes
//! are here. It is filled from RDRAM, whatever a dirty data line holds.
//! `docs/HARDWARE-AMBIGUITY.md`, entry 58, has the source of what each operation
//! leaves in a line.
//!
//! Cached accesses to anything but RDRAM go to the device. Play and exact caches
//! share the data-tag transitions and stall charges.

#![cfg_attr(
    not(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")),
    allow(dead_code)
)]

use std::cell::RefCell;

use crate::cpi::{
    self, ICacheLine, LineTransfer, TurnFetch, ICACHE_LINES, TAG_LO_PFN_SHIFT, TAG_LO_VALID,
};
use crate::data_bus::DataBus;
use crate::runtime::{trap_unsupported, DataAccessError, DataAccessKind, Rdram, RecompContext};

pub(crate) const DATA_LINES: usize = 512;
const DATA_LINE_SHIFT: u32 = 4;
const DATA_LINE_WORDS: usize = 4;
const CODE_LINE_WORDS: usize = 8;
const PAGE_BYTES: u32 = 1 << 12;
const PFN_MASK: u32 = 0xF_FFFF;

/// What Index Load Tag reads as PState for a valid data line, clean or dirty.
const TAG_LO_DATA_VALID: u32 = 0b11 << 6;

/// An invalid line keeps its page and dirty bit. Index Store Tag can revive it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DataTag {
    /// PA[31:12].
    page: u32,
    valid: bool,
    dirty: bool,
}

impl DataTag {
    fn holds(self, pa: u32) -> bool {
        self.valid && self.page == pa >> 12
    }

    fn write_back(&mut self, write: impl FnOnce(u32)) {
        if self.valid && self.dirty {
            write(self.page);
            crate::charge_mmio_stall_cycles(cpi::DCACHE_WRITE_BACK_CYCLES);
            self.dirty = false;
        }
    }

    fn refill(&mut self, pa: u32, write: impl FnOnce(u32)) {
        self.write_back(write);
        crate::charge_mmio_stall_cycles(cpi::DCACHE_MISS_CYCLES);
        *self = Self { page: pa >> 12, valid: true, dirty: false };
    }

    fn packed(self) -> u32 {
        self.page | u32::from(self.valid) << 31 | u32::from(self.dirty) << 30
    }

    fn unpack(tag: u32) -> Self {
        Self {
            page: tag & PFN_MASK,
            valid: tag & SAVED_VALID != 0,
            dirty: tag & SAVED_DIRTY != 0,
        }
    }

    /// Run the data cache's operation `op >> 2`, whose operand is at `pa`.
    fn data_operation(
        &mut self,
        ctx: &mut RecompContext,
        op: u8,
        pa: u32,
        write: impl FnOnce(u32),
    ) {
        let line = self;
        match op >> 2 {
            // Index Write Back Invalidate. A valid line also takes the page of
            // the operand.
            0 if line.valid => {
                let dirty = line.dirty;
                line.write_back(write);
                *line = DataTag { page: pa >> 12, valid: false, dirty };
            }
            // Index Load Tag. Dirty does not show.
            1 => {
                let state = if line.valid { TAG_LO_DATA_VALID } else { 0 };
                ctx.cop0_tag_lo = line.page << TAG_LO_PFN_SHIFT | state;
            }
            // Index Store Tag. Whether the line is dirty stays as it was.
            2 => {
                line.page = ctx.cop0_tag_lo >> TAG_LO_PFN_SHIFT & PFN_MASK;
                line.valid = ctx.cop0_tag_lo & TAG_LO_VALID != 0;
            }
            // Create Dirty Exclusive makes room for the operand's line and does
            // not read it. In spite of its name the line is clean until a store.
            3 if !line.holds(pa) => {
                line.write_back(write);
                *line = DataTag { page: pa >> 12, valid: true, dirty: false };
            }
            // Hit Invalidate drops what a store put there.
            4 if line.holds(pa) => line.valid = false,
            // Hit Write Back Invalidate.
            5 if line.holds(pa) => {
                let dirty = line.dirty;
                line.write_back(write);
                *line = DataTag { valid: false, dirty, ..*line };
            }
            // Hit Write Back.
            6 if line.holds(pa) => line.write_back(write),
            // 7 names no operation.
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DataLine {
    tag: DataTag,
    words: [u32; DATA_LINE_WORDS],
}

// The index includes VA[12], but this bit of the write address comes from PA.
fn line_address(index: usize, page: u32) -> u32 {
    page << 12 | ((index as u32) << DATA_LINE_SHIFT & (PAGE_BYTES - 1))
}

type Tags = [std::cell::Cell<u32>; DATA_LINES];

pub(crate) fn data_operation(tags: &Tags, ctx: &mut RecompContext, op: u8, va: u64, pa: u32) {
    let slot = &tags[data_index(va)];
    let mut tag = DataTag::unpack(slot.get());
    tag.data_operation(ctx, op, pa, |_| {});
    slot.set(tag.packed());
}

/// A span may only use a tag that the instruction would leave unchanged.
/// In particular a peek at an annulled store must never dirty its line.
#[inline]
pub(crate) fn unchanged(tags: &Tags, va: u64, pa: u32, access: DataAccessKind) -> bool {
    let tag = DataTag::unpack(tags[data_index(va)].get());
    tag.holds(pa) && (access == DataAccessKind::Load || tag.dirty)
}

#[inline(always)]
pub(crate) fn access(tags: &Tags, va: u64, pa: u32, access: DataAccessKind) {
    let slot = &tags[data_index(va)];
    let raw = slot.get();
    let expected = (pa >> 12) | SAVED_VALID;
    match access {
        DataAccessKind::Load => {
            if (raw & (PFN_MASK | SAVED_VALID)) == expected {
                return;
            }
        }
        DataAccessKind::Store => {
            if raw == (expected | SAVED_DIRTY) {
                return;
            }
        }
    }
    access_miss_or_clean_store(slot, raw, pa, access);
}

/// Update D-cache tags for one cached access and return any miss/writeback
/// stall cycles directly, avoiding TLS access when the caller already holds
/// `ExecutionState`.
#[inline(always)]
pub(crate) fn access_with_stalls(
    tags: &Tags,
    va: u64,
    pa: u32,
    access: DataAccessKind,
) -> u32 {
    let slot = &tags[data_index(va)];
    let raw = slot.get();
    let expected = (pa >> 12) | SAVED_VALID;
    match access {
        DataAccessKind::Load => {
            if (raw & (PFN_MASK | SAVED_VALID)) == expected {
                return 0;
            }
            let mut stalls = cpi::DCACHE_MISS_CYCLES;
            if raw & (SAVED_VALID | SAVED_DIRTY) == (SAVED_VALID | SAVED_DIRTY) {
                stalls += cpi::DCACHE_WRITE_BACK_CYCLES;
            }
            slot.set(expected);
            stalls
        }
        DataAccessKind::Store => {
            if raw == (expected | SAVED_DIRTY) {
                return 0;
            }
            let mut stalls = 0u32;
            if (raw & (PFN_MASK | SAVED_VALID)) != expected {
                stalls = cpi::DCACHE_MISS_CYCLES;
                if raw & (SAVED_VALID | SAVED_DIRTY) == (SAVED_VALID | SAVED_DIRTY) {
                    stalls += cpi::DCACHE_WRITE_BACK_CYCLES;
                }
            }
            slot.set(expected | SAVED_DIRTY);
            stalls
        }
    }
}

#[cold]
#[inline(never)]
fn access_miss_or_clean_store(
    slot: &std::cell::Cell<u32>,
    raw: u32,
    pa: u32,
    access: DataAccessKind,
) {
    let mut tag = DataTag::unpack(raw);
    if !tag.holds(pa) {
        tag.refill(pa, |_| {});
    }
    tag.dirty = access == DataAccessKind::Store;
    slot.set(tag.packed());
}

fn data_index(vaddr: u64) -> usize {
    (vaddr >> DATA_LINE_SHIFT) as usize % DATA_LINES
}

/// The contents of the caches, but for the tags of the instruction cache.
pub(crate) struct PrimaryCaches {
    data: [DataLine; DATA_LINES],
    /// What each instruction line was last filled with, valid or not.
    code: [[u32; CODE_LINE_WORDS]; ICACHE_LINES],
}

impl PrimaryCaches {
    fn cold() -> Box<Self> {
        Box::new(Self {
            data: [DataLine::default(); DATA_LINES],
            code: [[0; CODE_LINE_WORDS]; ICACHE_LINES],
        })
    }

    /// The word a fetch from `va` finds in its line, if the line holds `pa`.
    pub(crate) fn code_word(&self, va: u32, pa: u32) -> Option<u32> {
        cpi::lines_resident(va, &[ICacheLine::new(pa)])
            .then(|| self.code[cpi::line_index(va)][pa as usize / 4 % CODE_LINE_WORDS])
    }

    /// Read the line around `pa` into the one that `va` picks. The caller has
    /// set its tag.
    pub(crate) fn fill_code(&mut self, va: u32, pa: u32, rdram: &Rdram<'_>) {
        self.code[cpi::line_index(va)] = rdram.read_line(pa).unwrap_or_else(|| {
            trap_unsupported(format!(
                "an instruction-cache line would be filled from {pa:#010x}, outside RDRAM"
            ))
        });
    }

    /// Guest memory behind these caches.
    pub(crate) fn before<'c, 'm, 'r>(
        &'c mut self,
        rdram: &'m mut Rdram<'r>,
    ) -> CachedBus<'c, 'm, 'r> {
        CachedBus { caches: self, rdram }
    }
}

/// Guest memory as the CPU sees it through its data cache.
pub(crate) struct CachedBus<'c, 'm, 'r> {
    caches: &'c mut PrimaryCaches,
    rdram: &'m mut Rdram<'r>,
}

impl CachedBus<'_, '_, '_> {
    /// The line of a cached access to RDRAM, filled if it was not there. `None`
    /// if the access goes past the cache.
    fn line(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        access: DataAccessKind,
    ) -> Result<Option<&mut DataLine>, DataAccessError> {
        let Some(pa) = ctx.cached_data_address(vaddr, access)? else {
            return Ok(None);
        };
        let index = data_index(vaddr);
        let line = &mut self.caches.data[index];
        if !line.tag.holds(pa) {
            if !self.rdram.line_backed::<DATA_LINE_WORDS>(pa) {
                return Ok(None);
            }
            line.tag.refill(pa, |page| {
                self.rdram.write_back_data_line(line_address(index, page), &line.words);
            });
            line.words = self.rdram.read_line(pa).expect("validated data refill");
        }
        Ok(Some(line))
    }

    /// The aligned doubleword around a cached `vaddr`.
    fn load(&mut self, ctx: &RecompContext, vaddr: u64) -> Result<Option<u64>, DataAccessError> {
        let high = vaddr as usize >> 2 & 2;
        let line = self.line(ctx, vaddr, DataAccessKind::Load)?;
        Ok(line.map(|line| u64::from(line.words[high]) << 32 | u64::from(line.words[high + 1])))
    }

    /// Replace the `mask` bits of the aligned doubleword around a cached
    /// `vaddr`. False if the access goes past the cache.
    fn store(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        value: u64,
        mask: u64,
    ) -> Result<bool, DataAccessError> {
        let high = vaddr as usize >> 2 & 2;
        let Some(line) = self.line(ctx, vaddr, DataAccessKind::Store)? else {
            return Ok(false);
        };
        for (word, shift) in line.words[high..high + 2].iter_mut().zip([32, 0]) {
            let mask = (mask >> shift) as u32;
            *word = *word & !mask | (value >> shift) as u32 & mask;
        }
        line.tag.dirty = true;
        Ok(true)
    }
}

/// How far the `width` bytes at `at` lie above the end of their doubleword.
fn lane(at: u64, width: u32) -> u32 {
    64 - 8 * (width + (at as u32 & 7))
}

fn lane_mask(at: u64, width: u32) -> u64 {
    u64::MAX >> (64 - 8 * width) << lane(at, width)
}

macro_rules! cached_loads {
    ($($name:ident($($initial:ident)?) -> $ty:ty, $lanes:literal,
        |$at:ident, $dword:ident| $value:expr;)*) => {$(
        fn $name(
            &mut self,
            ctx: &RecompContext,
            $($initial: u64,)?
            vaddr: u64,
        ) -> Result<$ty, DataAccessError> {
            let Some($dword) = self.load(ctx, vaddr)? else {
                return Rdram::$name(self.rdram, ctx, $($initial,)? vaddr);
            };
            let $at = vaddr ^ ctx.re_xor($lanes);
            Ok($value)
        }
    )*};
}

macro_rules! cached_stores {
    ($($name:ident($ty:ty), $lanes:literal,
        |$at:ident, $value:ident| ($bits:expr, $mask:expr);)*) => {$(
        fn $name(
            &mut self,
            ctx: &RecompContext,
            vaddr: u64,
            $value: $ty,
        ) -> Result<(), DataAccessError> {
            let $at = vaddr ^ ctx.re_xor($lanes);
            if self.store(ctx, vaddr, $bits, $mask)? {
                return Ok(());
            }
            Rdram::$name(self.rdram, ctx, vaddr, $value)
        }
    )*};
}

impl DataBus for CachedBus<'_, '_, '_> {
    cached_loads! {
        try_load_w_translated() -> i32, 4, |at, dword| (dword >> lane(at, 4)) as i32;
        try_load_h_translated() -> i16, 6, |at, dword| (dword >> lane(at, 2)) as i16;
        try_load_hu_translated() -> u16, 6, |at, dword| (dword >> lane(at, 2)) as u16;
        try_load_b_translated() -> i8, 7, |at, dword| (dword >> lane(at, 1)) as i8;
        try_load_bu_translated() -> u8, 7, |at, dword| (dword >> lane(at, 1)) as u8;
        try_load_wl_translated(initial) -> i32, 7, |at, dword|
            Rdram::merge_wl(initial, at, (dword >> lane(at & !3, 4)) as u32);
        try_load_wr_translated(initial) -> u64, 7, |at, dword|
            Rdram::merge_wr(initial, at, (dword >> lane(at & !3, 4)) as u32);
        try_load_d_translated() -> u64, 0, |_at, dword| dword;
        try_load_dl_translated(initial) -> u64, 7, |at, dword| Rdram::merge_dl(initial, at, dword);
        try_load_dr_translated(initial) -> u64, 7, |at, dword| Rdram::merge_dr(initial, at, dword);
    }

    cached_stores! {
        try_store_w_translated(u32), 4, |at, value|
            (u64::from(value) << lane(at, 4), lane_mask(at, 4));
        try_store_h_translated(u32), 6, |at, value|
            (u64::from(value as u16) << lane(at, 2), lane_mask(at, 2));
        try_store_b_translated(u32), 7, |at, value|
            (u64::from(value as u8) << lane(at, 1), lane_mask(at, 1));
        // From the addressed byte to the end of its word, and from the start of
        // the word to that byte.
        try_store_wl_translated(u64), 7, |at, value| (
            u64::from((value as u32) >> (8 * (at & 3))) << lane(at & !3, 4),
            u64::from(u32::MAX >> (8 * (at & 3))) << lane(at & !3, 4)
        );
        try_store_wr_translated(u32), 7, |at, value| (
            u64::from(value << (24 - 8 * (at & 3))) << lane(at & !3, 4),
            u64::from(u32::MAX << (24 - 8 * (at & 3))) << lane(at & !3, 4)
        );
        try_store_d_translated(u64), 0, |_at, value| (value, u64::MAX);
        try_store_dl_translated(u64), 7, |at, value|
            (value >> (8 * (at & 7)), u64::MAX >> (8 * (at & 7)));
        try_store_dr_translated(u64), 7, |at, value|
            (value << (56 - 8 * (at & 7)), u64::MAX << (56 - 8 * (at & 7)));
    }

    fn cache_instruction(
        &mut self,
        ctx: &mut RecompContext,
        op: u8,
        vaddr: u64,
        turn: Option<TurnFetch<'_>>,
    ) -> Result<(), DataAccessError> {
        assert!(turn.is_none(), "exact caches are stepped and have no turns");
        let pa = cpi::cache_operand(ctx, vaddr)?;
        let va = vaddr as u32;
        match op & 3 {
            0 => match cpi::instruction_line_operation(ctx, op, vaddr, pa) {
                LineTransfer::None => {}
                LineTransfer::Fill => self.caches.fill_code(va, pa, self.rdram),
                LineTransfer::WriteBack => {
                    self.rdram.write_line(pa, &self.caches.code[cpi::line_index(va)]);
                }
            },
            1 => {
                let index = data_index(vaddr);
                let line = &mut self.caches.data[index];
                line.tag.data_operation(ctx, op, pa, |page| {
                    self.rdram.write_back_data_line(line_address(index, page), &line.words);
                });
            }
            // The secondary caches, which the VR4300 lacks.
            _ => {}
        }
        Ok(())
    }
}

thread_local! {
    static EXACT: RefCell<Option<Box<PrimaryCaches>>> = const { RefCell::new(None) };
}

/// Start a new run, with cold exact caches or with RDRAM in place of them.
pub fn select_exact(exact: bool) {
    EXACT.set(exact.then(PrimaryCaches::cold));
}

/// Whether this run has exact caches.
pub fn exact() -> bool {
    EXACT.with_borrow(Option::is_some)
}

/// The exact caches as plain numbers, for a save state or a digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrimaryCacheSnapshot {
    /// PA[31:12] of each data line, below whether it is valid (bit 31) and
    /// dirty (bit 30).
    pub data_tags: Vec<u32>,
    /// The words of each data line in turn.
    pub data_words: Vec<u32>,
    /// The words of each instruction line. [`cpi::icache_tags`] has the tags.
    pub code_words: Vec<u32>,
}

const SAVED_VALID: u32 = 1 << 31;
const SAVED_DIRTY: u32 = 1 << 30;

pub fn valid_data_tags(tags: &[u32]) -> bool {
    tags.len() == DATA_LINES
        && tags.iter().all(|tag| tag & !(SAVED_VALID | SAVED_DIRTY | PFN_MASK) == 0)
}

impl PrimaryCacheSnapshot {
    /// Whether the caches of this build could hold it.
    pub fn is_possible(&self) -> bool {
        let Self { data_tags, data_words, code_words } = self;
        valid_data_tags(data_tags)
            && data_words.len() == DATA_LINES * DATA_LINE_WORDS
            && code_words.len() == ICACHE_LINES * CODE_LINE_WORDS
    }
}

/// `None` for a run without exact caches.
pub fn snapshot() -> Option<PrimaryCacheSnapshot> {
    EXACT.with_borrow(|caches| {
        let caches = caches.as_ref()?;
        Some(PrimaryCacheSnapshot {
            data_tags: caches.data.iter().map(|line| line.tag.packed()).collect(),
            data_words: caches.data.iter().flat_map(|line| line.words).collect(),
            code_words: caches.code.as_flattened().to_vec(),
        })
    })
}

/// Put back what [`snapshot`] gave. The caller has asked
/// [`PrimaryCacheSnapshot::is_possible`].
pub fn restore(saved: Option<&PrimaryCacheSnapshot>) {
    EXACT.set(saved.map(|saved| {
        assert!(saved.is_possible(), "the saved caches have another shape");
        let mut caches = PrimaryCaches::cold();
        let words = saved.data_words.chunks_exact(DATA_LINE_WORDS);
        for ((line, tag), words) in caches.data.iter_mut().zip(&saved.data_tags).zip(words) {
            *line = DataLine {
                tag: DataTag::unpack(*tag),
                words: words.try_into().expect("a line of words"),
            };
        }
        caches.code.as_flattened_mut().copy_from_slice(&saved.code_words);
        caches
    }));
}

/// `run` with the exact caches, if this run has them.
pub(crate) fn with_exact<R>(run: impl FnOnce(Option<&mut PrimaryCaches>) -> R) -> R {
    EXACT.with_borrow_mut(|caches| run(caches.as_deref_mut()))
}

#[cfg(all(test, any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")))]
mod code_tests;
#[cfg(test)]
mod tests;
