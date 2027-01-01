//! Guest CPU cycle model (#357): documented VR4300 stalls beyond one PCycle
//! per instruction.
//!
//! Each lane charges static stalls and fetches when a block exits, into
//! the same per-thread stall account as device accesses
//! (`charge_mmio_stall_cycles`), so the slice budget and the executor
//! checkpoint see them. The issue clock also exposes static prefix costs
//! before each Count read or bus operation, without booking them twice.
//!
//! - **Static stalls**, a pure function of the instruction words: the
//!   dynamic lane precomputes them per admitted block
//!   ([`cumulative_static_stalls`]), and the AOT runners add the same
//!   per-instruction constants ([`own_stall`], [`interlock_stall`]).
//! - **Instruction-cache misses**, from a 16 KiB direct-mapped tag model
//!   checked per line at block exit or per attempted word on the issue
//!   clock ([`FetchUnit`]). The guest reads and writes the tags with `CACHE`
//!   ([`cache_instruction`]).
//!
//! - **Data-cache transfers** booked at the access, like MMIO. A Count write
//!   must not absorb transfers made later in its turn.
//!
//! Sources: NEC VR4300 User's Manual U10504EJ7V0UM00 ("UM") and the n64brew
//! VR4300 page. Uncached data accesses and FPU early-out
//! are data-dependent and not modeled here. [`crate::primary_cache`] keeps the
//! bytes of the lines for a run that asked for them.

use std::cell::Cell;
use std::num::NonZeroU32;

use crate::runtime::{DataAccessError, DataAccessKind, RecompContext, TranslatedDataAddress};

/// UM Table 11-2: an I-cache refill stalls 14-15 PClocks plus the memory
/// access time M, counting one cycle per word of the 8-word line. The N64
/// SysAD bus moves one word per MasterClock (1.5 PCycles), which makes the
/// fixed part 19 PCycles.
pub const ICACHE_REFILL_FIXED_CYCLES: u32 = 19;

/// The RDRAM access time M seen by a CPU line refill. No public hardware
/// measurement exists; n64brew's SysAD page gives "about 10-20+ clock wait
/// time" in MasterClocks. This takes the 20-MasterClock end: 30 PCycles.
pub const RDRAM_ACCESS_CYCLES: u32 = 30;

/// Estimated 16-byte transfer: the single-read fixed cost and M used below,
/// plus four SysAD words at 1.5 PCycles. HARDWARE-AMBIGUITY 58.
pub const DCACHE_MISS_CYCLES: u32 = 9 + RDRAM_ACCESS_CYCLES + 6;
pub const DCACHE_WRITE_BACK_CYCLES: u32 = DCACHE_MISS_CYCLES;

/// An exception stalls the pipeline two PCycles before its vector (UM 4.7,
/// p.114).
pub const EXCEPTION_ENTRY_STALL: u32 = 2;

/// Total PCycles one instruction-cache miss stalls the pipeline.
pub const ICACHE_MISS_CYCLES: u32 = ICACHE_REFILL_FIXED_CYCLES + RDRAM_ACCESS_CYCLES;

/// Extra PCycles of an uncached (KSEG1) instruction fetch: a single-word
/// SysAD read, UM Table 11-1's fixed part without the line transfer, plus M.
pub const UNCACHED_FETCH_EXTRA_CYCLES: u32 = 9 + RDRAM_ACCESS_CYCLES;

const ICACHE_LINE_SHIFT: u32 = 5;
pub(crate) const ICACHE_LINE_BYTES: u32 = 1 << ICACHE_LINE_SHIFT;
pub(crate) const ICACHE_LINES: usize = 512;
/// Beside the page frame number in a tag. An invalid line keeps its number.
const ICACHE_TAG_VALID: u32 = 1 << 31;
const ICACHE_TAG_PFN: u32 = 0xF_FFFF;

/// The physical address of one I-cache line that a block fetches. Blocks are
/// stored by physical address, and one may run at several virtual ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ICacheLine(u32);

impl ICacheLine {
    #[inline]
    pub fn new(pa: u32) -> Self {
        Self(pa & !(ICACHE_LINE_BYTES - 1))
    }

    /// UM p.276: PA[31:12].
    #[inline]
    fn tag(self) -> u32 {
        (self.0 >> 12) | ICACHE_TAG_VALID
    }
}

/// UM p.276: the I-cache is virtually indexed, by VA[13:5].
#[inline]
pub(crate) fn line_index(va: u32) -> usize {
    (va >> ICACHE_LINE_SHIFT) as usize % ICACHE_LINES
}

/// The address of each of the lines fetched in a row from `va` on.
#[inline]
fn in_a_row(va: u32) -> impl Fn(usize) -> u32 {
    move |line| va.wrapping_add((line as u32) << ICACHE_LINE_SHIFT)
}

/// The lines fetched by a block's instructions, given their physical
/// addresses in fetch order, and for each instruction `k` how many of those
/// lines the first `k + 1` instructions span.
pub fn block_lines(physical: impl IntoIterator<Item = u32>) -> (Vec<ICacheLine>, Vec<u8>) {
    let mut lines: Vec<ICacheLine> = Vec::new();
    let mut spanned = Vec::new();
    for pa in physical {
        let line = ICacheLine::new(pa);
        if lines.last() != Some(&line) {
            lines.push(line);
        }
        spanned.push(u8::try_from(lines.len()).expect("a block spans at most 255 lines"));
    }
    (lines, spanned)
}

/// Whether instruction fetches at `va` bypass the cache (KSEG1).
#[inline]
pub fn fetch_is_uncached(va: u32) -> bool {
    (0xA000_0000..0xC000_0000).contains(&va)
}

/// Whether a completed control transfer keeps its last executed word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferPolicy {
    Carry,
    Clear,
}

/// The CPU's part of the per-thread execution state. It lives beside the cycle
/// account, so a turn finds both with one lookup.
pub(crate) struct ClockState {
    issue_timing: Cell<Option<TransferPolicy>>,
    pub(crate) predecessor: Cell<Option<u32>>,
    /// See [`crate::span::within`].
    pub(crate) room: Cell<Option<u32>>,
    /// See [`crate::span::sampled`].
    pub(crate) sampled_lines: Cell<u32>,
    /// See [`TurnFetch`].
    ahead: Cell<Ahead>,
    icache: [Cell<u32>; ICACHE_LINES],
    pub(crate) dcache: [Cell<u32>; crate::primary_cache::DATA_LINES],
}

impl ClockState {
    pub(crate) const fn new() -> Self {
        Self {
            issue_timing: Cell::new(None),
            predecessor: Cell::new(None),
            room: Cell::new(None),
            sampled_lines: Cell::new(0),
            ahead: Cell::new(Ahead { words: 0, stall: 0 }),
            icache: [const { Cell::new(0) }; ICACHE_LINES],
            dcache: [const { Cell::new(0) }; crate::primary_cache::DATA_LINES],
        }
    }

    pub(crate) fn c_turn_tags(&self) -> Option<*const Cell<u32>> {
        (self.ahead.get().words == 0
            && self.room.get().is_none()
            && self.issue_timing.get().is_none())
        .then_some(self.icache.as_ptr())
    }

    /// Fetch `words` words in order from `va`, whose physical address is `pa`,
    /// and return the stall cycles.
    #[inline]
    pub(crate) fn fetch(&self, va: u32, pa: u32, words: u32) -> u32 {
        if words == 0 {
            return 0;
        }
        if fetch_is_uncached(va) {
            return words * UNCACHED_FETCH_EXTRA_CYCLES;
        }
        let first = pa >> ICACHE_LINE_SHIFT;
        let last = pa.wrapping_add(4 * (words - 1)) >> ICACHE_LINE_SHIFT;
        let at = in_a_row(va);
        (first..=last)
            .enumerate()
            .map(|(nth, line)| {
                fetch_line(&self.icache, at(nth), ICacheLine(line << ICACHE_LINE_SHIFT))
            })
            .sum()
    }

    /// Fetch cost of the running turn's first `words` words from `va`/`pa` without
    /// mutating I-cache tags (which [`charge_turn`] updates when the turn finishes).
    #[inline]
    pub(crate) fn peek_fetch(&self, va: u32, pa: u32, words: u32) -> u32 {
        let ahead = self.ahead.get();
        let (va, pa, words) = ahead.behind(va, pa, words);
        ahead.stall + self.peek(va, pa, words)
    }

    fn peek(&self, va: u32, pa: u32, words: u32) -> u32 {
        if words == 0 {
            return 0;
        }
        if fetch_is_uncached(va) {
            return words * UNCACHED_FETCH_EXTRA_CYCLES;
        }
        let first = pa >> ICACHE_LINE_SHIFT;
        let last = pa.wrapping_add(4 * (words - 1)) >> ICACHE_LINE_SHIFT;
        let at = in_a_row(va);
        let lines = (first..=last)
            .enumerate()
            .map(|(nth, line)| (line_index(at(nth)), ICacheLine(line << ICACHE_LINE_SHIFT).tag()));
        if last.wrapping_sub(first) < ICACHE_LINES as u32 {
            lines
                .map(|(index, tag)| if self.icache[index].get() == tag { 0 } else { ICACHE_MISS_CYCLES })
                .sum()
        } else {
            let mut tags = self.icache.each_ref().map(Cell::get);
            lines
                .map(|(index, tag)| if std::mem::replace(&mut tags[index], tag) == tag { 0 } else { ICACHE_MISS_CYCLES })
                .sum()
        }
    }

    /// [`Self::fetch`] at the end of a turn, whose first words `CACHE` may have
    /// fetched already.
    #[inline]
    pub(crate) fn fetch_at_exit(&self, va: u32, pa: u32, words: u32) -> u32 {
        let ahead = self.ahead.take();
        if ahead.words == 0 {
            self.fetch(va, pa, words)
        } else {
            self.fetch_behind(ahead, va, pa, words)
        }
    }

    #[cold]
    fn fetch_behind(&self, ahead: Ahead, va: u32, pa: u32, words: u32) -> u32 {
        let (va, pa, rest) = ahead.behind(va, pa, words);
        ahead.stall + self.fetch(va, pa, rest)
    }
}

/// The words of the running turn that are fetched already, and what that
/// stalled. The turn books it at its end, with the rest.
#[derive(Clone, Copy, Debug, Default)]
struct Ahead {
    words: u32,
    stall: u32,
}

impl Ahead {
    /// Where the rest of the turn's `words` words from `va`/`pa` starts, and how
    /// many they are.
    fn behind(self, va: u32, pa: u32, words: u32) -> (u32, u32, u32) {
        let rest = words
            .checked_sub(self.words)
            .expect("CACHE fetched words that its turn did not run");
        let bytes = 4 * self.words;
        (va.wrapping_add(bytes), pa.wrapping_add(bytes), rest)
    }
}

/// The first words of a turn of the block clock, as far as they were fetched.
///
/// Such a turn fetches its lines when it ends. `CACHE` sees and changes the tags,
/// so the lines up to its own come in first, as on hardware. A line that it
/// invalidates is then fetched again for the words behind it.
///
/// Only a [`TurnStart`] makes one for a dynamic block. The number of words and
/// the lines they span therefore always come from the same place.
#[derive(Clone, Copy, Debug)]
pub struct TurnFetch<'a> {
    start: TurnStart<'a>,
    words: NonZeroU32,
}

/// Where a turn enters its code, before any word of it is fetched.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TurnStart<'a> {
    va: u32,
    lines: TurnLines<'a>,
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    not(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")),
    allow(dead_code)
)]
enum TurnLines<'a> {
    /// All of them follow the one at this physical address.
    Row { pa: u32 },
    /// Those of a dynamic block, whose slot can lie in another page, and how many
    /// of them the words up to each one span. `CACHE` ends such a block.
    Block(&'a [ICacheLine], &'a [u8]),
}

impl<'a> TurnStart<'a> {
    /// A turn of a generated bank, which is KSEG0 or KSEG1 code.
    pub(crate) fn generated(entry_pc: u32) -> Self {
        Self { va: entry_pc, lines: TurnLines::Row { pa: entry_pc & 0x1FFF_FFFF } }
    }

    /// A dynamic block entered at `va`.
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    pub(crate) fn block(va: u32, lines: &'a [ICacheLine], spanned: &'a [u8]) -> Self {
        Self { va, lines: TurnLines::Block(lines, spanned) }
    }

    /// Up to and including the word `index` words behind the first.
    #[inline]
    pub(crate) fn through(self, index: u32) -> TurnFetch<'a> {
        let words = NonZeroU32::MIN.checked_add(index).expect("a turn is no longer than its bank");
        TurnFetch { start: self, words }
    }

    /// Up to the word at `pc`, which follows from the first in a row.
    pub(crate) fn up_to(self, pc: u32) -> TurnFetch<'a> {
        self.through(pc.wrapping_sub(self.va) / 4)
    }
}

impl TurnFetch<'_> {
    /// `words` words of a generated bank, for its `CACHE` at the last of them.
    pub fn generated(entry_pc: u32, words: u32) -> Self {
        let words = NonZeroU32::new(words).expect("CACHE is a word of its own turn");
        TurnFetch { start: TurnStart::generated(entry_pc), words }
    }

    #[cold]
    pub(crate) fn fetch_ahead(self) {
        let Self { start: TurnStart { va, lines }, words } = self;
        // An uncached word touches no tag.
        if fetch_is_uncached(va) {
            return;
        }
        with_clock(|clock| {
            let stall = match lines {
                TurnLines::Row { pa } => clock.fetch_at_exit(va, pa, words.get()),
                TurnLines::Block(lines, spanned) => {
                    assert_eq!(clock.ahead.get().words, 0, "CACHE ends a dynamic block");
                    fetch_row(&clock.icache, va, spanned_lines(lines, spanned, words))
                }
            };
            clock.ahead.set(Ahead { words: words.get(), stall });
        });
    }
}

/// Those of a block's `lines` that its first `words` words span.
#[inline]
fn spanned_lines<'a>(
    lines: &'a [ICacheLine],
    spanned: &[u8],
    words: NonZeroU32,
) -> &'a [ICacheLine] {
    &lines[..usize::from(spanned[words.get() as usize - 1])]
}

fn with_clock<R>(run: impl FnOnce(&ClockState) -> R) -> R {
    crate::runtime::with_execution(|execution| run(&execution.clock))
}

fn with_icache<R>(run: impl FnOnce(&[Cell<u32>; ICACHE_LINES]) -> R) -> R {
    with_clock(|clock| run(&clock.icache))
}

/// Installed beside the CPU's tags when a block program is selected.
pub fn set_issue_timing(policy: Option<TransferPolicy>) {
    with_clock(|clock| clock.issue_timing.set(policy));
    flush_predecessor();
}

pub fn transfer_policy() -> Option<TransferPolicy> {
    with_clock(|clock| clock.issue_timing.get())
}

pub fn issue_timing() -> bool {
    transfer_policy().is_some()
}

pub fn predecessor() -> Option<u32> {
    with_clock(|clock| clock.predecessor.get())
}

pub fn restore_predecessor(saved: Option<u32>) {
    with_clock(|clock| clock.predecessor.set(saved));
}

pub fn flush_predecessor() {
    with_clock(|clock| clock.predecessor.set(None));
}

/// Static prefixes already contain every interlock except the one at entry.
#[inline]
pub fn incoming_stall(first: u32) -> u32 {
    predecessor().map_or(0, |word| interlock_stall(word, first))
}

#[inline]
pub fn retire_straight(word: u32) {
    with_clock(|clock| clock.predecessor.set(Some(word)));
}

/// The slot is the predecessor only if it executed. An annul leaves the branch.
#[inline]
pub fn retire_transfer(last: u32) {
    with_clock(|clock| {
        let carry = clock.issue_timing.get() == Some(TransferPolicy::Carry);
        clock.predecessor.set(carry.then_some(last));
    });
}

/// A rejected data access undoes the entire issuing unit. A pair can
/// displace two unrelated lines, including across a mapped page edge.
#[derive(Default)]
pub struct FetchUnit {
    prior: u32,
    replaced: [Option<(u16, u32)>; 2],
}

impl FetchUnit {
    #[inline]
    pub fn begin(&mut self, stalls: &mut u32, va: u32, pa: u32) {
        self.prior = *stalls;
        self.replaced[1] = None;
        self.replaced[0] = issue_fetch(stalls, va, pa);
    }

    #[inline]
    pub fn slot(&mut self, stalls: &mut u32, va: u32, pa: u32) {
        self.replaced[1] = issue_fetch(stalls, va, pa);
    }

    #[cold]
    pub fn rollback(self) -> u32 {
        with_icache(|tags| {
            for (index, old) in self.replaced.into_iter().rev().flatten() {
                tags[usize::from(index)].set(old);
            }
        });
        self.prior
    }
}

#[inline]
fn issue_fetch(stalls: &mut u32, va: u32, pa: u32) -> Option<(u16, u32)> {
    if fetch_is_uncached(va) {
        *stalls += UNCACHED_FETCH_EXTRA_CYCLES;
        return None;
    }
    let index = line_index(va);
    with_icache(|tags| {
        let old = tags[index].get();
        let cost = fetch_line(tags, va, ICacheLine::new(pa));
        *stalls += cost;
        (cost != 0).then_some((index as u16, old))
    })
}

#[inline]
fn fetch_line(tags: &[Cell<u32>; ICACHE_LINES], va: u32, line: ICacheLine) -> u32 {
    let slot = &tags[line_index(va)];
    if slot.get() == line.tag() {
        0
    } else {
        slot.set(line.tag());
        ICACHE_MISS_CYCLES
    }
}

/// Fetch `lines` in a row from `va`, record each miss's refill and return the
/// stall cycles.
pub fn fetch_lines(va: u32, lines: &[ICacheLine]) -> u32 {
    with_icache(|tags| fetch_row(tags, va, lines))
}

#[inline]
fn fetch_row(tags: &[Cell<u32>; ICACHE_LINES], va: u32, lines: &[ICacheLine]) -> u32 {
    let at = in_a_row(va);
    let fetch = |(nth, &line)| fetch_line(tags, at(nth), line);
    lines.iter().enumerate().map(fetch).sum()
}

/// Combined I-cache fetch and CPU stall charge for one completed block-clock
/// dynamic block, sharing one `EXECUTION` TLS access.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline(always)]
pub(crate) fn charge_direct_block_exit_with(
    execution: &crate::runtime::ExecutionState,
    va: u32,
    lines: &[ICacheLine],
    spanned: &[u8],
    words: NonZeroU32,
    static_stall: u32,
) {
    let fetch_stall = if fetch_is_uncached(va) {
        words.get() * UNCACHED_FETCH_EXTRA_CYCLES
    } else {
        let clock = &execution.clock;
        let ahead = clock.ahead.take();
        if ahead.words == 0 {
            let row = spanned_lines(lines, spanned, words);
            if row.len() == 1 {
                fetch_line(&clock.icache, va, row[0])
            } else {
                fetch_row(&clock.icache, va, row)
            }
        } else {
            assert_eq!(ahead.words, words.get(), "CACHE ends a dynamic block");
            ahead.stall
        }
    };
    let owed = static_stall + fetch_stall;
    if owed != 0 {
        execution
            .stall_cycles
            .set(execution.stall_cycles.get().saturating_add(owed));
        execution
            .cpu_stall_cycles
            .set(execution.cpu_stall_cycles.get().saturating_add(owed));
    }
}

/// The fetch cost at its exit of the words that `turn` ran.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline]
pub(crate) fn fetch_block(turn: TurnFetch<'_>) -> u32 {
    let TurnFetch { start: TurnStart { va, lines }, words } = turn;
    if fetch_is_uncached(va) {
        return words.get() * UNCACHED_FETCH_EXTRA_CYCLES;
    }
    with_clock(|clock| match lines {
        TurnLines::Row { pa } => clock.fetch_at_exit(va, pa, words.get()),
        TurnLines::Block(lines, spanned) => {
            let ahead = clock.ahead.take();
            if ahead.words == 0 {
                fetch_row(&clock.icache, va, spanned_lines(lines, spanned, words))
            } else {
                assert_eq!(ahead.words, words.get(), "CACHE ends a dynamic block");
                ahead.stall
            }
        }
    })
}

/// Whether every one of `lines` in a row from `va` would hit, so that
/// [`fetch_lines`] would charge nothing and change no tag.
pub(crate) fn lines_resident(va: u32, lines: &[ICacheLine]) -> bool {
    let at = in_a_row(va);
    with_icache(|tags| {
        lines
            .iter()
            .enumerate()
            .all(|(nth, line)| tags[line_index(at(nth))].get() == line.tag())
    })
}

/// What fetching `line` at `va` would cost now. Changes no tag.
pub(crate) fn line_cost(va: u32, line: ICacheLine) -> u32 {
    if lines_resident(va, &[line]) {
        0
    } else {
        ICACHE_MISS_CYCLES
    }
}

/// Book one AOT runner turn: the static `stall` its arms added, plus the
/// fetch cost of the `fetched` instructions it ran in order from `entry_pc`.
/// AOT banks are KSEG0 or KSEG1 code, whose physical address is
/// `entry_pc & 0x1FFF_FFFF`.
#[inline(never)]
pub fn charge_turn(entry_pc: u32, fetched: u32, stall: u32) {
    let fetch = |clock: &ClockState| {
        clock.fetch_at_exit(entry_pc, entry_pc & 0x1FFF_FFFF, fetched)
    };
    let owed = stall + with_clock(fetch);
    if owed != 0 {
        crate::charge_cpu_stall_cycles(owed);
    }
}

/// Read-only counterpart to [`charge_turn`]'s fetch cost for the first
/// `fetched` instructions of a native turn starting at `entry_pc`.
#[inline]
pub fn peek_turn_fetch_cost(entry_pc: u32, fetched: u32) -> u32 {
    with_clock(|clock| clock.peek_fetch(entry_pc, entry_pc & 0x1FFF_FFFF, fetched))
}

/// Fetch cost of `retired` instructions run in order from `va`, whose
/// physical address is `pa`: one uncached word read each in KSEG1, otherwise
/// the I-cache lines they span. The AOT runners pass `va & 0x1FFF_FFFF` as
/// `pa`, which is exact for KSEG0 code.
pub fn block_fetch_cost(va: u32, pa: u32, retired: u32) -> u32 {
    with_clock(|clock| clock.fetch(va, pa, retired))
}

/// The part of [`block_fetch_cost`] for one word that goes through the cache.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub(crate) fn cached_fetch_cost(va: u32, pa: u32) -> u32 {
    fetch_lines(va, &[ICacheLine::new(pa)])
}

/// The physical address of the operand of a `CACHE`, or the exception it
/// raises. UM p.405 lists TLB Refill, TLB Invalid and Address Error for every
/// operation, those by index included. The last means a load (nemu64-test,
/// `address_error_exception`): the operand has to be word-aligned.
pub(crate) fn cache_operand(ctx: &RecompContext, vaddr: u64) -> Result<u32, DataAccessError> {
    let access = DataAccessKind::Load;
    if vaddr & 3 != 0 {
        return Err(DataAccessError::AddressError { vaddr, access });
    }
    Ok(match ctx.translate_data_address(vaddr, access)? {
        TranslatedDataAddress::Direct(address) => address as u32 & 0x1FFF_FFFF,
        TranslatedDataAddress::DirectPhysical(pa) | TranslatedDataAddress::Mapped(pa) => pa,
    })
}

/// TagLo for the instruction cache (UM 5.3.15): the page frame number above
/// PState, whose upper bit means valid.
pub(crate) const TAG_LO_VALID: u32 = 1 << 7;
pub(crate) const TAG_LO_PFN_SHIFT: u32 = 8;

/// Run `CACHE op, vaddr`. A fault changes nothing. RDRAM holds what every cache
/// line would, so only the tags change. [`crate::primary_cache`] has the bytes
/// of both for a run that asked for them. `turn` is the block clock turn up to this
/// instruction; on the issue clock its line is in already.
///
/// UM p.405: bits [1:0] select the cache (0 = primary instruction), bits [4:2]
/// the operation. `docs/HARDWARE-AMBIGUITY.md`, entry 57, has the source of what
/// each one leaves in the tag.
pub fn cache_instruction(
    ctx: &mut RecompContext,
    op: u8,
    vaddr: u64,
    turn: Option<TurnFetch<'_>>,
) -> Result<(), DataAccessError> {
    let pa = cache_operand(ctx, vaddr)?;
    match op & 3 {
        0 => {
            if let Some(turn) = turn {
                turn.fetch_ahead();
            }
            instruction_line_operation(ctx, op, vaddr, pa);
        }
        1 => with_clock(|clock| {
            crate::primary_cache::data_operation(&clock.dcache, ctx, op, vaddr, pa)
        }),
        _ => {}
    }
    Ok(())
}

/// What an operation does with the bytes of its instruction-cache line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineTransfer {
    None,
    /// The line gets those at the operand.
    Fill,
    /// They go to the operand, which the line holds.
    WriteBack,
}

/// Do to the tag what the operation `op >> 2` does. Its operand is at `pa`.
pub(crate) fn instruction_line_operation(
    ctx: &mut RecompContext,
    op: u8,
    vaddr: u64,
    pa: u32,
) -> LineTransfer {
    let (pfn, valid) = (pa >> 12, (pa >> 12) | ICACHE_TAG_VALID);
    with_icache(|tags| {
        let slot = &tags[line_index(vaddr as u32)];
        match op >> 2 {
            // Index Invalidate.
            0 => slot.set(pfn),
            // Index Load Tag.
            1 => {
                let tag = slot.get();
                let state = if tag & ICACHE_TAG_VALID != 0 { TAG_LO_VALID } else { 0 };
                ctx.cop0_tag_lo = (tag & ICACHE_TAG_PFN) << TAG_LO_PFN_SHIFT | state;
            }
            // Index Store Tag.
            2 => {
                let tag_lo = ctx.cop0_tag_lo;
                let state = if tag_lo & TAG_LO_VALID != 0 { ICACHE_TAG_VALID } else { 0 };
                slot.set(tag_lo >> TAG_LO_PFN_SHIFT & ICACHE_TAG_PFN | state);
            }
            // Hit Invalidate.
            4 if slot.get() == valid => slot.set(pfn),
            // Fill.
            5 => {
                slot.set(valid);
                return LineTransfer::Fill;
            }
            // Hit Write Back.
            6 if slot.get() == valid => return LineTransfer::WriteBack,
            // 3 and 7 name no operation.
            _ => {}
        }
        LineTransfer::None
    })
}

/// A successful translated data transfer, before any subsequent Count read.
#[inline]
pub(crate) fn data_access(ctx: &RecompContext, va: u64, access: DataAccessKind) {
    if let Ok(Some(pa)) = ctx.cached_data_address(va, access) {
        if pa < crate::RDRAM_LEN as u32 {
            with_clock(|clock| crate::primary_cache::access(&clock.dcache, va, pa, access));
        }
    }
}

#[inline]
pub(crate) fn span_data_access(ctx: &RecompContext, va: u64, access: DataAccessKind) -> bool {
    match ctx.cached_data_address(va, access) {
        Ok(None) => true,
        Ok(Some(pa)) => with_clock(|clock| {
            crate::primary_cache::unchanged(&clock.dcache, va, pa, access)
        }),
        Err(_) => false,
    }
}

pub fn dcache_tags() -> [u32; crate::primary_cache::DATA_LINES] {
    with_clock(|clock| clock.dcache.each_ref().map(Cell::get))
}

pub fn restore_dcache_tags(saved: &[u32; crate::primary_cache::DATA_LINES]) {
    with_clock(|clock| clock.dcache.iter().zip(saved).for_each(|(slot, &tag)| slot.set(tag)));
}

/// Start a run with both timing caches cold.
pub fn reset_caches() {
    reset_icache();
    restore_dcache_tags(&[0; crate::primary_cache::DATA_LINES]);
}

/// Start a new run with a cold instruction cache.
pub fn reset_icache() {
    restore_icache_tags(&[0; ICACHE_LINES]);
}

/// The tag of every instruction-cache line. Later fetches charge cycles by it,
/// so a save state must carry it.
pub fn icache_tags() -> [u32; ICACHE_LINES] {
    with_icache(|tags| std::array::from_fn(|line| tags[line].get()))
}

/// The dependency of the abandoned timeline goes too. A snapshot that carries
/// its own puts it back with [`restore_predecessor`] afterwards.
pub fn restore_icache_tags(saved: &[u32; ICACHE_LINES]) {
    flush_predecessor();
    with_clock(|clock| {
        clock.ahead.take();
        clock.icache.iter().zip(saved).for_each(|(slot, &tag)| slot.set(tag));
    });
}

fn opcode(word: u32) -> u32 {
    word >> 26
}
fn rs(word: u32) -> u32 {
    (word >> 21) & 31
}
fn rt(word: u32) -> u32 {
    (word >> 16) & 31
}
fn fs(word: u32) -> u32 {
    (word >> 11) & 31
}
fn fd(word: u32) -> u32 {
    (word >> 6) & 31
}
fn funct(word: u32) -> u32 {
    word & 63
}

const COP1: u32 = 0x11;
const FMT_S: u32 = 16;
const FMT_D: u32 = 17;

fn is_gpr_load(word: u32) -> bool {
    matches!(
        opcode(word),
        0x1A | 0x1B | 0x20..=0x27 | 0x30 | 0x34 | 0x37
    )
}

fn is_fpr_load(word: u32) -> bool {
    matches!(opcode(word), 0x31 | 0x35)
}

fn is_store(word: u32) -> bool {
    matches!(opcode(word), 0x28..=0x2E | 0x38 | 0x39 | 0x3C | 0x3D | 0x3F)
}

/// Whether `word` loads or stores data.
pub fn is_memory_op(word: u32) -> bool {
    is_gpr_load(word) || is_fpr_load(word) || is_store(word)
}

/// A COP1 arithmetic, conversion or compare instruction (fmt S/D/W/L).
fn is_fpu_computation(word: u32) -> bool {
    opcode(word) == COP1 && matches!(rs(word), FMT_S | FMT_D | 20 | 21)
}

/// FPU computations that read `ft`: the two-operand arithmetic and compares.
/// Unary ops leave the field zero, so matching it would invent a dependency.
fn fpu_reads(word: u32, reg: u32) -> bool {
    is_fpu_computation(word)
        && (fs(word) == reg || ((funct(word) <= 0x03 || funct(word) >= 0x30) && rt(word) == reg))
}

fn is_fpu_compare(word: u32) -> bool {
    is_fpu_computation(word) && funct(word) >= 0x30
}

/// UM Table 3-12: MULT/MULTU 5, DMULT/DMULTU 8, DIV/DIVU 37, DDIV/DDIVU 69
/// cycles; the whole pipeline stalls at issue (p.109), so N-1 are extra.
fn multiply_divide_extra(word: u32) -> u32 {
    if opcode(word) != 0 {
        return 0;
    }
    match funct(word) {
        0x18 | 0x19 => 4,
        0x1C | 0x1D => 7,
        0x1A | 0x1B => 36,
        0x1E | 0x1F => 68,
        _ => 0,
    }
}

/// UM Table 7-14, latency minus one. FP operations run in the integer
/// pipeline and stall it (p.95), so repeat rate equals latency.
fn fpu_extra(word: u32) -> u32 {
    if !is_fpu_computation(word) {
        return 0;
    }
    let fmt = rs(word);
    let double = fmt == FMT_D;
    match funct(word) {
        0x00 | 0x01 => 2,
        0x02 => if double { 7 } else { 4 },
        0x03 | 0x04 => if double { 57 } else { 28 },
        0x08..=0x0F => 4,
        0x20 => if fmt == FMT_D { 1 } else if fmt == FMT_S { 0 } else { 4 },
        0x21 => if fmt == FMT_S { 0 } else { 4 },
        0x24 | 0x25 => 4,
        _ => 0,
    }
}

/// Interlock cycles `next` waits for its immediate predecessor `prev`.
fn interlock(prev: u32, next: u32) -> u32 {
    // UM p.110 load interlock; n64brew: the detector compares the next
    // instruction's rs and rt fields whether or not they are real sources,
    // and GPR loads interlock only with non-float instructions.
    if is_gpr_load(prev) {
        let dest = rt(prev);
        return u32::from(
            dest != 0 && opcode(next) != COP1 && (rs(next) == dest || rt(next) == dest),
        );
    }
    // UM p.230 Table 7-13: an FPR load interlocks with a float consumer.
    if is_fpr_load(prev) {
        let dest = rt(prev);
        return u32::from(fpu_reads(next, dest));
    }
    // UM p.111: a store holds the data cache for two cycles.
    if is_store(prev) {
        return u32::from(is_memory_op(next));
    }
    // UM p.230: no EX-to-EX bypass for FP results or compare conditions.
    if is_fpu_compare(prev) {
        return u32::from(opcode(next) == COP1 && rs(next) == 8);
    }
    if is_fpu_computation(prev) {
        return u32::from(fpu_reads(next, fd(prev)));
    }
    0
}

/// Extra PCycles `word` costs on its own: multiply/divide and FPU latency.
pub fn own_stall(word: u32) -> u32 {
    multiply_divide_extra(word) + fpu_extra(word)
}

/// Extra PCycles `next` waits for `prev`, the instruction before it.
#[inline]
pub fn interlock_stall(prev: u32, next: u32) -> u32 {
    // Only COP1, loads and stores hold the next word up, and no opcode below
    // is one of them.
    if opcode(prev) < COP1 {
        return 0;
    }
    interlock(prev, next)
}

/// Extra PCycles of `word`, including its interlock with `prev`.
pub fn instruction_stall(prev: Option<u32>, word: u32) -> u32 {
    own_stall(word) + prev.map_or(0, |prev| interlock_stall(prev, word))
}

/// `stalls[k]` is the static stall of the first `k + 1` instructions of a
/// straight-line block.
pub fn cumulative_static_stalls(words: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut prev = None;
    let mut total = 0;
    words
        .into_iter()
        .map(|word| {
            total += instruction_stall(prev, word);
            prev = Some(word);
            total
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOP: u32 = 0;
    const LW_T0_0_SP: u32 = 0x8FA8_0000;
    const ADDU_T1_T0_T0: u32 = 0x0108_4821;
    const ADDU_T1_T2_T2: u32 = 0x014A_4821;
    const SW_T0_0_SP: u32 = 0xAFA8_0000;
    const MULT_T0_T1: u32 = 0x0109_0018;
    const DDIV_T0_T1: u32 = 0x0109_001E;
    const DIV_S_F0_F2_F4: u32 = 0x4604_1003;
    const ADD_D_F6_F0_F2: u32 = 0x4622_0180;
    const C_EQ_S_F0_F2: u32 = 0x4602_0032;
    const BC1T: u32 = 0x4501_0003;
    const LWC1_F0: u32 = 0xC7A0_0000;

    #[test]
    fn no_opcode_below_cop1_holds_the_next_word_up() {
        let nexts = [ADDU_T1_T0_T0, SW_T0_0_SP, LWC1_F0, DIV_S_F0_F2_F4, BC1T];
        for opcode in 0..COP1 {
            // t0 as target and destination, with every function code.
            for prev in (0..64).map(|function| opcode << 26 | 0x0008_4000 | function) {
                assert!(nexts.iter().all(|&next| interlock(prev, next) == 0));
            }
        }
    }

    #[test]
    fn a_load_stalls_only_the_next_instruction_that_names_its_register() {
        assert_eq!(cumulative_static_stalls([LW_T0_0_SP, ADDU_T1_T0_T0]), [0, 1]);
        assert_eq!(cumulative_static_stalls([LW_T0_0_SP, ADDU_T1_T2_T2]), [0, 0]);
        assert_eq!(cumulative_static_stalls([LW_T0_0_SP, NOP, ADDU_T1_T0_T0]), [0, 0, 0]);
        // n64brew: the field match fires even for a second load into the
        // same register, whose rt is a destination, not a source.
        assert_eq!(cumulative_static_stalls([LW_T0_0_SP, LW_T0_0_SP]), [0, 1]);
        assert_eq!(cumulative_static_stalls([0x8FA0_0000, NOP]), [0, 0]);
    }

    #[test]
    fn a_store_holds_the_data_cache_for_the_next_memory_operation() {
        assert_eq!(cumulative_static_stalls([SW_T0_0_SP, LW_T0_0_SP]), [0, 1]);
        assert_eq!(cumulative_static_stalls([SW_T0_0_SP, NOP]), [0, 0]);
    }

    #[test]
    fn multiply_divide_and_fpu_charge_the_manual_tables() {
        assert_eq!(instruction_stall(None, MULT_T0_T1), 4);
        assert_eq!(instruction_stall(None, DDIV_T0_T1), 68);
        assert_eq!(instruction_stall(None, DIV_S_F0_F2_F4), 28);
        assert_eq!(instruction_stall(None, ADD_D_F6_F0_F2), 2);
        // DIV.S writes f0; ADD.D reads f0 next without a bypass.
        assert_eq!(cumulative_static_stalls([DIV_S_F0_F2_F4, ADD_D_F6_F0_F2]), [28, 31]);
        assert_eq!(cumulative_static_stalls([C_EQ_S_F0_F2, BC1T]), [0, 1]);
        assert_eq!(cumulative_static_stalls([LWC1_F0, ADD_D_F6_F0_F2]), [0, 3]);
        // MOV.S f2, f4 has ft = 0 but reads only fs: no dependency on f0.
        const MOV_S_F2_F4: u32 = 0x4600_2086;
        assert_eq!(cumulative_static_stalls([DIV_S_F0_F2_F4, MOV_S_F2_F4]), [28, 28]);
        assert_eq!(cumulative_static_stalls([LWC1_F0, MOV_S_F2_F4]), [0, 0]);
    }

    #[test]
    fn the_icache_misses_once_per_cold_line_and_after_invalidation() {
        reset_icache();
        let mut ctx = RecompContext::default();
        let mut cache = |op, vaddr| cache_instruction(&mut ctx, op, vaddr, None);
        let (first, second) = (0x8000_0FF8, 0x8000_1000);
        let (lines, spanned) = block_lines([0x0FF8, 0x0FFC, 0x1000]);
        assert_eq!(lines.len(), 2);
        assert_eq!(spanned, [1, 1, 2]);
        assert_eq!(fetch_lines(first, &lines), 2 * ICACHE_MISS_CYCLES);
        assert_eq!(fetch_lines(first, &lines), 0);
        // Same index, different physical page: a conflict miss.
        assert_eq!(fetch_lines(0x8000_4FF8, &block_lines([0x4FF8]).0), ICACHE_MISS_CYCLES);
        let kseg0 = 0xFFFF_FFFF_8000_1000;
        cache(0x10, kseg0).unwrap();
        assert_eq!(fetch_lines(second, &lines[1..]), ICACHE_MISS_CYCLES);
        cache(0x00, kseg0).unwrap();
        assert_eq!(fetch_lines(second, &lines[1..]), ICACHE_MISS_CYCLES);
        // A data-cache op leaves the I-cache alone, and so does an operand
        // that raises.
        cache(0x01, kseg0).unwrap();
        cache(0x00, kseg0 + 2).unwrap_err();
        cache(0x00, 0x0040_1000).unwrap_err();
        assert_eq!(fetch_lines(second, &lines[1..]), 0);
    }

    #[test]
    fn a_sequential_run_pays_for_the_lines_its_retired_instructions_span() {
        reset_icache();
        assert_eq!(block_fetch_cost(0x8000_0FF8, 0x0FF8, 0), 0);
        // 0x0FF8..0x1004: two lines, both cold.
        assert_eq!(block_fetch_cost(0x8000_0FF8, 0x0FF8, 4), 2 * ICACHE_MISS_CYCLES);
        // The same lines through the per-instruction slab path now hit.
        let (lines, _) = block_lines([0x0FF8, 0x0FFC, 0x1000, 0x1004]);
        assert_eq!(fetch_lines(0x8000_0FF8, &lines), 0);
        assert_eq!(block_fetch_cost(0xA000_0FF8, 0x0FF8, 3), 3 * UNCACHED_FETCH_EXTRA_CYCLES);
    }
}
