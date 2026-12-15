//! Guest CPU cycle model (#357): documented VR4300 stalls beyond one PCycle
//! per instruction.
//!
//! The model has two parts, both charged into the same per-thread stall
//! account as device accesses (`charge_mmio_stall_cycles`), so the slice
//! budget, interior CP0 Count reads and the executor checkpoint see them:
//!
//! - **Static stalls**, a pure function of the instruction words, computed
//!   once per admitted block ([`cumulative_static_stalls`]).
//! - **Instruction-cache misses**, from a 16 KiB direct-mapped tag model
//!   checked once per cache line a block spans ([`fetch_lines`]).
//!
//! Sources: NEC VR4300 User's Manual U10504EJ7V0UM00 ("UM") and the n64brew
//! VR4300 page. Data-cache misses, uncached data accesses and FPU early-out
//! are data-dependent and not modeled here.

use std::cell::RefCell;

/// UM Table 11-2: an I-cache refill stalls 14-15 PClocks plus the memory
/// access time M, counting one cycle per word of the 8-word line. The N64
/// SysAD bus moves one word per MasterClock (1.5 PCycles), which makes the
/// fixed part 19 PCycles.
pub const ICACHE_REFILL_FIXED_CYCLES: u32 = 19;

/// The RDRAM access time M seen by a CPU line refill. No public hardware
/// measurement exists; n64brew's SysAD page gives "about 10-20+ clock wait
/// time" in MasterClocks. This takes the 20-MasterClock end: 30 PCycles.
pub const RDRAM_ACCESS_CYCLES: u32 = 30;

/// Total PCycles one instruction-cache miss stalls the pipeline.
pub const ICACHE_MISS_CYCLES: u32 = ICACHE_REFILL_FIXED_CYCLES + RDRAM_ACCESS_CYCLES;

/// Extra PCycles of an uncached (KSEG1) instruction fetch: a single-word
/// SysAD read, UM Table 11-1's fixed part without the line transfer, plus M.
pub const UNCACHED_FETCH_EXTRA_CYCLES: u32 = 9 + RDRAM_ACCESS_CYCLES;

const ICACHE_LINE_SHIFT: u32 = 5;
const ICACHE_LINES: usize = 512;
const ICACHE_TAG_VALID: u32 = 1 << 31;

/// One I-cache line a block fetches: the virtual index and the physical tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ICacheLine {
    index: u16,
    tag: u32,
}

impl ICacheLine {
    /// UM p.276: the I-cache is virtually indexed by VA[13:5] and physically
    /// tagged by PA[31:12]. Blocks are stored by physical address, so the
    /// model indexes by PA[13:5]: exact for KSEG0 code, and for a TLB-mapped
    /// 4 KiB page off only in index bits 12-13.
    pub fn new(pa: u32) -> Self {
        Self {
            index: ((pa >> ICACHE_LINE_SHIFT) as usize % ICACHE_LINES) as u16,
            tag: (pa >> 12) | ICACHE_TAG_VALID,
        }
    }
}

/// The lines fetched by a block's instructions, given their physical
/// addresses in fetch order.
pub fn block_lines(physical: impl IntoIterator<Item = u32>) -> Vec<ICacheLine> {
    let mut lines: Vec<ICacheLine> = Vec::new();
    for pa in physical {
        let line = ICacheLine::new(pa);
        if lines.last() != Some(&line) {
            lines.push(line);
        }
    }
    lines
}

/// Whether instruction fetches at `va` bypass the cache (KSEG1).
pub fn fetch_is_uncached(va: u32) -> bool {
    (0xA000_0000..0xC000_0000).contains(&va)
}

struct ICache {
    tags: [u32; ICACHE_LINES],
}

thread_local! {
    static ICACHE: RefCell<ICache> = const { RefCell::new(ICache { tags: [0; ICACHE_LINES] }) };
}

/// Fetch `lines`, record each miss's refill and return the stall cycles.
pub fn fetch_lines(lines: &[ICacheLine]) -> u32 {
    ICACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let mut stall = 0;
        for line in lines {
            let slot = &mut cache.tags[usize::from(line.index)];
            if *slot != line.tag {
                *slot = line.tag;
                stall += ICACHE_MISS_CYCLES;
            }
        }
        stall
    })
}

/// Apply a `CACHE` instruction to the I-cache model. `op` is the instruction's
/// 5-bit operation field, `va` its effective address and `pa` the translated
/// address when one exists (the model indexes by it, see [`ICacheLine::new`]).
/// UM p.405: bits [1:0] select the cache (0 = primary instruction), bits
/// [4:2] the operation. Index Invalidate (0) and Index Store Tag (2, which
/// libultra uses with TagLo = 0) clear the indexed line; Hit Invalidate (4)
/// clears it only when the tag matches, so it does nothing without `pa`.
pub fn icache_op(op: u8, va: u32, pa: Option<u32>) {
    if op & 3 != 0 {
        return;
    }
    let index = (pa.unwrap_or(va) >> ICACHE_LINE_SHIFT) as usize % ICACHE_LINES;
    ICACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let slot = &mut cache.tags[index];
        match op >> 2 {
            0 | 2 => *slot = 0,
            4 if pa.is_some_and(|pa| *slot == ((pa >> 12) | ICACHE_TAG_VALID)) => *slot = 0,
            _ => {}
        }
    });
}

/// Start a new run with a cold instruction cache.
pub fn reset_icache() {
    ICACHE.with(|cache| cache.borrow_mut().tags = [0; ICACHE_LINES]);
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

fn is_memory_op(word: u32) -> bool {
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

/// Extra PCycles of `word`, including its interlock with `prev`.
pub fn instruction_stall(prev: Option<u32>, word: u32) -> u32 {
    multiply_divide_extra(word) + fpu_extra(word) + prev.map_or(0, |prev| interlock(prev, word))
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
        let lines = block_lines([0x0FF8, 0x0FFC, 0x1000]);
        assert_eq!(lines.len(), 2);
        assert_eq!(fetch_lines(&lines), 2 * ICACHE_MISS_CYCLES);
        assert_eq!(fetch_lines(&lines), 0);
        // Same index, different physical page: a conflict miss.
        assert_eq!(fetch_lines(&block_lines([0x4FF8])), ICACHE_MISS_CYCLES);
        icache_op(0x10, 0x8000_1000, Some(0x1000));
        assert_eq!(fetch_lines(&lines[1..]), ICACHE_MISS_CYCLES);
        icache_op(0x00, 0x8000_1000, None);
        assert_eq!(fetch_lines(&lines[1..]), ICACHE_MISS_CYCLES);
        // A data-cache op leaves the I-cache alone.
        icache_op(0x01, 0x8000_1000, None);
        assert_eq!(fetch_lines(&lines[1..]), 0);
        // Hit Invalidate on an untranslated mapped address cannot know the
        // physical tag, so it leaves the line resident.
        icache_op(0x10, 0x0040_1000, None);
        assert_eq!(fetch_lines(&lines[1..]), 0);
    }
}
