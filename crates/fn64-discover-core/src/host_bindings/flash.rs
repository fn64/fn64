//! Flash-cartridge (`osPfsIsPlug`-adjacent) sector-erase/read-array/init
//! recognizers, and the programmed-IO discovery entry point.

use super::core::{
    collapse_overlapping_runs, imm, is_addiu, is_jr_ra, jal_field, op, rs, rt, HostBinding,
    HostBindingSymbol,
};
use super::io::{epi_io_wrapper_targets, is_raw_epi_device_io};

/// Recognize the public `osFlashReadId(u32 *flash_type, u32 *flash_maker)`.
///
/// Public N64 FlashRAM Programming Manual: the device is placed in Silicon ID
/// mode by writing command `0xE1` through `osEPiWriteIo`, followed by an
/// 8-byte PI DMA read of `(flash_type, flash_maker)` and completion wait.
fn is_flash_read_id(words: &[u32], epi_write: u32) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    if !body.iter().any(|word| is_lui_immediate(*word, 0xe100)) {
        return false;
    }
    if has_any_lui_immediate(body, &[0x3c00, 0x4b00, 0x7800, 0xb400, 0xa500, 0xf000]) {
        return false;
    }
    if flash_calls_to(body, epi_write).is_empty() {
        return false;
    }
    // The 8-byte Silicon ID DMA transfer (two 32-bit ID words) and the
    // surrounding status/cache/DMA/wait call sequence.
    body.iter().any(|word| is_load_u16_immediate(*word, 8))
        && body
            .iter()
            .filter(|word| jal_field(**word).is_some())
            .count()
            >= 4
}

/// Recognize the public `osFlashReadStatus(u8 *flash_status)`.
///
/// Public manual: status-read mode is selected with command `0xD2` through
/// `osEPiWriteIo`, read back through `osEPiReadIo`, and stored as a single
/// status byte (`sb`) without a busy-poll loop or other Flash commands.
fn is_flash_read_status(words: &[u32], epi_write: u32, epi_read: u32) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    if !body.iter().any(|word| is_lui_immediate(*word, 0xd200)) {
        return false;
    }
    if has_any_lui_immediate(
        body,
        &[0x3c00, 0x4b00, 0x7800, 0xb400, 0xa500, 0xe100, 0xf000],
    ) {
        return false;
    }
    if flash_calls_to(body, epi_write).is_empty() || flash_calls_to(body, epi_read).is_empty() {
        return false;
    }
    body.iter().any(|word| op(*word) == 0x28)
        && !body
            .iter()
            .any(|word| matches!(op(*word), 4 | 5) && imm(*word) < 0)
}

/// Recognize the public `osFlashClearStatus(void)`.
///
/// Public manual: selects status mode with command `0xD2` through
/// `osEPiWriteIo`, then writes zero through a second `osEPiWriteIo` without
/// reading back status or issuing any erase/program/read-array command.
fn is_flash_clear_status(words: &[u32], epi_write: u32, epi_read: u32) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    if !body.iter().any(|word| is_lui_immediate(*word, 0xd200)) {
        return false;
    }
    if has_any_lui_immediate(
        body,
        &[0x3c00, 0x4b00, 0x7800, 0xb400, 0xa500, 0xe100, 0xf000],
    ) {
        return false;
    }
    flash_calls_to(body, epi_write).len() >= 2
        && flash_calls_to(body, epi_read).is_empty()
        && !body.iter().any(|word| op(*word) == 0x28)
}

/// Recognize the public `osFlashAllErase(void) -> s32`.
///
/// Public manual: full-chip erase issues command `0x3C` followed by execute
/// command `0x78` through `osEPiWriteIo`, then polls status through
/// `osEPiReadIo` in a loop with a backward branch (which separates the
/// blocking `osFlashAllErase` from the non-blocking `osFlashAllEraseThrough`).
fn is_flash_all_erase(words: &[u32], epi_write: u32, epi_read: u32) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    if !body.iter().any(|word| is_lui_immediate(*word, 0x3c00))
        || !body.iter().any(|word| is_lui_immediate(*word, 0x7800))
    {
        return false;
    }
    if has_any_lui_immediate(body, &[0x4b00, 0xa500, 0xe100, 0xf000]) {
        return false;
    }
    if flash_calls_to(body, epi_write).len() < 2 {
        return false;
    }
    let Some(read_at) = flash_calls_to(body, epi_read).first().copied() else {
        return false;
    };
    body[read_at..]
        .iter()
        .any(|word| matches!(op(*word), 4 | 5) && imm(*word) < 0)
}

/// Recognize the public `osFlashWriteBuffer(OSIoMesg *, s32, void *,
/// OSMesgQueue *) -> s32`.
///
/// Public manual: enters page-buffer write mode with command `0xB4` through
/// `osEPiWriteIo`, then starts a 128-byte (`0x80`) PI DMA write without
/// issuing page-program (`0xA5`) or polling status.
fn is_flash_write_buffer(words: &[u32], epi_write: u32, epi_read: u32) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    if !body.iter().any(|word| is_lui_immediate(*word, 0xb400))
        || body.iter().any(|word| is_lui_immediate(*word, 0xa500))
    {
        return false;
    }
    if flash_calls_to(body, epi_write).is_empty() || !flash_calls_to(body, epi_read).is_empty() {
        return false;
    }
    body.iter().any(|word| is_load_u16_immediate(*word, 0x80))
        && body
            .iter()
            .filter(|word| jal_field(**word).is_some())
            .count()
            >= 2
}

/// Recognize the public `osFlashWriteArray(u32 page_num) -> s32`.
///
/// Public manual: commits the staged 128-byte page buffer to `page_num` with
/// command `0xA5` through `osEPiWriteIo` (observed: some builds also issue
/// `0xB4` before `0xA5`), then polls status through `osEPiReadIo` in a loop
/// with a backward branch.
fn is_flash_write_array(words: &[u32], epi_write: u32, epi_read: u32) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    if !body.iter().any(|word| is_lui_immediate(*word, 0xa500)) {
        return false;
    }
    if has_any_lui_immediate(body, &[0x3c00, 0x4b00, 0x7800, 0xe100, 0xf000]) {
        return false;
    }
    if flash_calls_to(body, epi_write).is_empty() {
        return false;
    }
    let Some(read_at) = flash_calls_to(body, epi_read).first().copied() else {
        return false;
    };
    body[read_at..]
        .iter()
        .any(|word| matches!(op(*word), 4 | 5) && imm(*word) < 0)
}

/// Recognize the public `osFlashSectorErase(u32 page_num) -> s32`.
///
/// Public N64 FlashRAM Programming Manual: the sector is selected by writing
/// command `0x4B` carrying the page number, the erase is launched with command
/// `0x78`, and the caller then polls status until the busy bit clears. Both
/// commands are delivered through the title's own resolved `osEPiWriteIo` and
/// the poll reads back through its resolved `osEPiReadIo`.
///
/// Parameterising on the resolved wrapper addresses is what makes this
/// discriminating: the two command constants alone co-occur in fourteen corpus
/// titles, but only a routine that issues them through *this* title's
/// programmed-IO seam is that title's sector erase.
fn is_flash_sector_erase(words: &[u32], epi_write: u32, epi_read: u32) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    if !body.iter().any(|word| is_lui_immediate(*word, 0x4b00))
        || !body.iter().any(|word| is_lui_immediate(*word, 0x7800))
    {
        return false;
    }
    if has_any_lui_immediate(body, &[0x3c00, 0xa500, 0xe100, 0xf000]) {
        return false;
    }
    if flash_calls_to(body, epi_write).len() < 2 {
        return false;
    }
    let Some(read_at) = flash_calls_to(body, epi_read).first().copied() else {
        return false;
    };
    // The documented busy poll: a backward branch after reading status.
    body[read_at..]
        .iter()
        .any(|word| matches!(op(*word), 4 | 5) && imm(*word) < 0)
}

/// Recognize the public `osFlashReadArray(OSIoMesg *, s32 pri, u32 page,
/// void *dram, u32 nPages, OSMesgQueue *mq) -> s32`.
///
/// Public manual: the device is placed in read-array mode with command `0xF0`
/// before any transfer, and pages are moved in a loop. The fifth and sixth o32
/// arguments arrive on the caller's frame, above this routine's own.
fn is_flash_read_array(words: &[u32], epi_write: u32, epi_read: u32) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let frame = -imm(words[0]);
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    if !body.iter().any(|word| is_lui_immediate(*word, 0xf000)) {
        return false;
    }
    if flash_calls_to(body, epi_write).is_empty() || flash_calls_to(body, epi_read).is_empty() {
        return false;
    }
    // o32 arguments five and six live above this routine's own frame.
    let stack_arguments = body
        .iter()
        .filter(|word| op(**word) == 0x23 && rs(**word) == 29 && imm(**word) >= frame)
        .count();
    if stack_arguments < 2 {
        return false;
    }
    body.iter()
        .any(|word| matches!(op(*word), 4 | 5) && imm(*word) < 0)
}

/// Recognize the public `osFlashInit(void) -> OSPiHandle *`.
///
/// Public `<PR/os_flash.h>` fixes the handle this routine builds, and building
/// it is the routine's whole contract: device type 8, latency 5, pageSize
/// `0x0F`, relDuration 2, pulse `0x0C`, domain 1, and the uncached device base
/// `0xA800_0000`. It is idempotent, comparing the stored base against that
/// constant and returning the existing handle when already initialised.
///
/// This one is not parameterised on the programmed-IO seam, because a title may
/// call `osFlashInit` before anything reaches the device. It does not need to
/// be: the seven published constants together are specific enough that the
/// whole 287-ROM corpus originally yielded exactly the titles that genuinely
/// link the routine (each verified by disassembly), and a post-change 222-ROM
/// local NTSC before/after sweep yielded identical `osFlashInit` matches.
fn is_flash_init(words: &[u32]) -> bool {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }
    let Some(body) = flash_body_to_return(words) else {
        return false;
    };
    // The published uncached FlashRAM device base.
    if !body.iter().any(|word| is_lui_immediate(*word, 0xa800)) {
        return false;
    }
    // The six published byte-width handle fields.
    let has_immediate = |value: u16| {
        body.iter()
            .any(|word| op(*word) == 9 && rs(*word) == 0 && (*word as u16) == value)
    };
    if ![8u16, 5, 0x0c, 0x0f, 2, 1].into_iter().all(has_immediate) {
        return false;
    }
    // Those fields are stored as bytes into the handle.
    if body.iter().filter(|word| op(**word) == 0x28).count() < 6 {
        return false;
    }
    // The idempotence guard.
    body.iter().any(|word| op(*word) == 4)
}

/// Extract the aligned KSEG0 guest BSS address of the static FlashRAM
/// `OSPiHandle` built and returned by a discovered `osFlashInit` routine.
///
/// Public `<PR/os_flash.h>` fixes the seven fields written by `osFlashInit`:
/// `type=8` (`+4`), `latency=5` (`+5`), `pageSize=0x0f` (`+6`),
/// `relDuration=2` (`+7`), `pulse=0x0c` (`+8`), `domain=1` (`+9`), and
/// `baseAddress=0xa800_0000` (`+12`). Tracks constant address expressions
/// linearly through the routine body (ignoring branch targets, including the
/// `jr $ra` delay slot, and clobbering caller-saved registers across
/// `jal`/`jalr`/`bltzal`/`bgezal` calls). Returns `Some(vram)` only when at
/// least four distinct handle-field stores agree on one aligned KSEG0 address
/// whose full 116-byte `OSPiHandle` span fits inside 8 MiB RDRAM
/// (`0x8000_0000..=0x807f_ff8c`) and any statically known `$v0` return value
/// matches that exact address. Fails closed (`None`) on any ambiguity.
pub fn extract_flash_handle_vram(
    words: &[u32],
    va_start: u32,
    flash_init_vram: u32,
) -> Option<u32> {
    if !va_start.is_multiple_of(4) || !flash_init_vram.is_multiple_of(4) {
        return None;
    }
    let rel = flash_init_vram.checked_sub(va_start)?;
    let start_idx = (rel / 4) as usize;
    if start_idx >= words.len() {
        return None;
    }
    let max_words = FLASH_INIT_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS;
    let window = &words[start_idx..(start_idx + max_words).min(words.len())];
    let jr_idx = (4..window.len()).find(|&idx| is_jr_ra(window[idx]))?;
    let end_idx = jr_idx.checked_add(1)?;
    if end_idx >= window.len() {
        return None;
    }
    let body = &window[..=end_idx];

    let mut regs: [Option<u32>; 32] = [None; 32];
    regs[0] = Some(0);
    let mut field_bases: [(u32, u32); 7] = [(0, 0); 7];
    let mut field_seen_mask: u8 = 0;
    let mut unique_base: Option<u32> = None;
    let mut conflict = false;
    let mut pending_call_clobber = false;

    let mut record_field = |slot: usize, offset: u32, store_addr: u32| {
        let base = store_addr.wrapping_sub(offset);
        if let Some(prev) = unique_base {
            if prev != base {
                conflict = true;
                return;
            }
        } else {
            unique_base = Some(base);
        }
        field_bases[slot] = (offset, base);
        field_seen_mask |= 1u8 << slot;
    };

    for &word in body {
        let apply_clobber_after = pending_call_clobber;
        pending_call_clobber = false;

        let opcode = op(word);
        let r_rs = rs(word) as usize;
        let r_rt = rt(word) as usize;
        let r_rd = ((word >> 11) & 0x1f) as usize;
        let funct = word & 0x3f;

        match opcode {
            // SPECIAL
            0x00 => match funct {
                // addu / add
                0x20 | 0x21 => {
                    if r_rd != 0 {
                        regs[r_rd] = match (regs[r_rs], regs[r_rt]) {
                            (Some(a), Some(b)) => Some(a.wrapping_add(b)),
                            _ => None,
                        };
                    }
                }
                // or
                0x25 => {
                    if r_rd != 0 {
                        regs[r_rd] = match (regs[r_rs], regs[r_rt]) {
                            (Some(a), Some(b)) => Some(a | b),
                            _ => None,
                        };
                    }
                }
                // jr
                0x08 => {}
                // jalr
                0x09 => {
                    if r_rd != 0 {
                        regs[r_rd] = None;
                    }
                    pending_call_clobber = true;
                }
                // Other SPECIAL ops: invalidate rd if nonzero (nop writes rd=0).
                _ => {
                    if r_rd != 0 {
                        regs[r_rd] = None;
                    }
                }
            },
            // jal
            0x03 => {
                pending_call_clobber = true;
            }
            // addiu / addi
            0x08 | 0x09 => {
                if r_rt != 0 {
                    regs[r_rt] = regs[r_rs].map(|v| v.wrapping_add(imm(word) as u32));
                }
            }
            // ori
            0x0d => {
                if r_rt != 0 {
                    regs[r_rt] = regs[r_rs].map(|v| v | u32::from(word as u16));
                }
            }
            // lui
            0x0f => {
                if r_rt != 0 {
                    regs[r_rt] = Some(u32::from(word as u16) << 16);
                }
            }
            // sb rt, imm(rs)
            0x28 => {
                if let (Some(base_reg), Some(val)) = (regs[r_rs], regs[r_rt]) {
                    let addr = base_reg.wrapping_add(imm(word) as u32);
                    match val {
                        8 => record_field(0, 4, addr),
                        5 => record_field(1, 5, addr),
                        0x0f => record_field(2, 6, addr),
                        2 => record_field(3, 7, addr),
                        0x0c => record_field(4, 8, addr),
                        1 => record_field(5, 9, addr),
                        _ => {}
                    }
                }
            }
            // sw rt, imm(rs)
            0x2b => {
                if let (Some(base_reg), Some(0xa800_0000)) = (regs[r_rs], regs[r_rt]) {
                    let addr = base_reg.wrapping_add(imm(word) as u32);
                    record_field(6, 12, addr);
                }
            }
            // REGIMM: bltzal/bgezal/bltzall/bgezall (rt 0x10..=0x13) clobber
            // caller-saved registers + $ra after their delay slot.
            0x01 => {
                if (0x10..=0x13).contains(&r_rt) {
                    pending_call_clobber = true;
                }
            }
            // Branches, jumps, stores, cache, COP1/2 stores don't write a GPR rt.
            0x02 | 0x04..=0x07 | 0x14..=0x17 | 0x29 | 0x2a | 0x2c..=0x2f | 0x31 | 0x35
            | 0x39 | 0x3d | 0x3f => {}
            // Loads & remaining I-type ALU ops overwrite rt.
            _ => {
                if r_rt != 0 {
                    regs[r_rt] = None;
                }
            }
        }

        if apply_clobber_after {
            for r in (1..=15).chain(24..=25).chain(std::iter::once(31)) {
                regs[r] = None;
            }
        }
        regs[0] = Some(0);
    }

    if conflict || field_seen_mask.count_ones() < 4 {
        return None;
    }
    let handle_vram = unique_base?;
    let _ = field_bases;
    const FLASH_HANDLE_SPAN: u32 = 116;
    const RDRAM_MAX_LEN: u32 = 0x0080_0000;
    if !(0x8000_0000..0xa000_0000).contains(&handle_vram) || !handle_vram.is_multiple_of(4) {
        return None;
    }
    let physical = handle_vram & 0x1fff_ffff;
    if physical
        .checked_add(FLASH_HANDLE_SPAN)
        .is_none_or(|end| end > RDRAM_MAX_LEN)
    {
        return None;
    }
    if let Some(returned_v0) = regs[2] {
        if returned_v0 != handle_vram {
            return None;
        }
    }
    Some(handle_vram)
}

/// The instruction range from a routine's frame setup to its first `jr $ra`.
fn flash_body_to_return(words: &[u32]) -> Option<&[u32]> {
    (4..words.len())
        .find(|index| is_jr_ra(words[*index]))
        .map(|end| &words[..end])
}

/// Indices of direct calls to `target` within a routine body.
fn flash_calls_to(body: &[u32], target: u32) -> Vec<usize> {
    let field = (target & 0x0fff_ffff) >> 2;
    body.iter()
        .enumerate()
        .filter_map(|(index, word)| (jal_field(*word) == Some(field)).then_some(index))
        .collect()
}

fn is_lui_immediate(word: u32, immediate: u16) -> bool {
    op(word) == 0x0f && rs(word) == 0 && (word as u16) == immediate
}

fn has_any_lui_immediate(body: &[u32], immediates: &[u16]) -> bool {
    immediates
        .iter()
        .any(|&immediate| body.iter().any(|word| is_lui_immediate(*word, immediate)))
}

fn is_load_u16_immediate(word: u32, immediate: u16) -> bool {
    matches!(op(word), 0x09 | 0x0d) && rs(word) == 0 && (word as u16) == immediate
}

/// Whether `word` is a MIPS branch or jump instruction whose successor word is
/// a delay slot belonging to the preceding routine.
fn is_branch_or_jump(word: u32) -> bool {
    matches!(op(word), 0x01..=0x07 | 0x14..=0x17)
        || (op(word) == 0 && matches!(word & 0x3f, 0x08 | 0x09))
}

/// Whether `word` is an `$sp`-independent setup instruction (`lui`, non-`$sp`
/// `addiu`/`ori`, or non-`$sp` `lw`) that IDO/GCC `-O2` may schedule ahead of
/// a routine's `addiu $sp, $sp, -N` frame allocation.
fn is_pre_frame_setup(word: u32) -> bool {
    if word == 0 {
        return false;
    }
    match op(word) {
        0x0f => rs(word) == 0 && rt(word) != 29,
        0x09 | 0x0d => rs(word) != 29 && rt(word) != 29,
        0x23 => rs(word) != 29 && rt(word) != 29,
        _ => false,
    }
}

/// Whether `word` reads or writes `$sp` (register 29) in a standard I-type or
/// R-type encoding, used to keep scheduled-prologue recovery from crossing
/// into a preceding routine's stack epilogue.
fn touches_sp(word: u32) -> bool {
    match op(word) {
        0 => {
            let rd = (word >> 11) & 31;
            rs(word) == 29 || rt(word) == 29 || rd == 29
        }
        0x02 | 0x03 => false,
        _ => rs(word) == 29 || rt(word) == 29,
    }
}

/// Recover a routine's callable entry when the compiler hoisted `$sp`-independent
/// instructions ahead of `addiu $sp, $sp, -N` (observed in `osFlashWriteArray`
/// and hoisted `osFlashClearStatus` prologues).
///
/// When direct `jal` call sites in `words` target an address within the safe
/// pre-frame span `[safe_lower..=sp_index]`, the unique call target wins: this
/// both prevents absorbing adjacent data/jump-table words before a normal
/// `addiu $sp` entry and recovers hoisted instructions beyond the narrow
/// fallback set (`lui`/`addiu`/`ori`/`lw`). When no direct `jal` targets the
/// span (e.g. dead/unreferenced Flash helpers or standalone synthetic tests),
/// the fallback walks back across `$sp`-independent setup instructions without
/// crossing `nop`, branches/jumps, delay slots, or `$sp` instructions.
fn scheduled_prologue_entry(words: &[u32], va_start: u32, sp_index: usize) -> usize {
    const MAX_PRE_FRAME_WORDS: usize = 4;
    let lower = sp_index.saturating_sub(MAX_PRE_FRAME_WORDS);
    let mut safe_lower = sp_index;
    while safe_lower > lower {
        let prev = safe_lower - 1;
        if prev > 0 && is_branch_or_jump(words[prev - 1]) {
            break;
        }
        let word = words[prev];
        if word == 0 || is_branch_or_jump(word) || touches_sp(word) {
            break;
        }
        safe_lower = prev;
    }

    let mut targeted = [false; MAX_PRE_FRAME_WORDS + 1];
    let segment_hi = va_start & 0xf000_0000;
    for &word in words {
        if let Some(field) = jal_field(word) {
            let target_vram = segment_hi | (field << 2);
            if let Some(byte_off) = target_vram.checked_sub(va_start) {
                let idx = (byte_off / 4) as usize;
                if (safe_lower..=sp_index).contains(&idx) {
                    targeted[idx - lower] = true;
                }
            }
        }
    }
    let jal_hits = (safe_lower..=sp_index)
        .filter(|&idx| targeted[idx - lower])
        .collect::<Vec<_>>();
    if let [only_target] = jal_hits[..] {
        return only_target;
    }
    if jal_hits.contains(&sp_index) {
        return sp_index;
    }

    let mut entry = sp_index;
    while entry > safe_lower {
        let prev = entry - 1;
        if !is_pre_frame_setup(words[prev]) {
            break;
        }
        entry = prev;
    }
    entry
}

pub(super) const FLASH_MAX_PRE_FRAME_WORDS: usize = 4;
pub(super) const FLASH_INIT_WINDOW_WORDS: usize = 70;
pub(super) const FLASH_READ_ID_WINDOW_WORDS: usize = 96;
pub(super) const FLASH_READ_STATUS_WINDOW_WORDS: usize = 64;
pub(super) const FLASH_CLEAR_STATUS_WINDOW_WORDS: usize = 40;
pub(super) const FLASH_ALL_ERASE_WINDOW_WORDS: usize = 96;
pub(super) const FLASH_SECTOR_ERASE_WINDOW_WORDS: usize = 88;
pub(super) const FLASH_WRITE_BUFFER_WINDOW_WORDS: usize = 64;
pub(super) const FLASH_WRITE_ARRAY_WINDOW_WORDS: usize = 104;
pub(super) const FLASH_READ_ARRAY_WINDOW_WORDS: usize = 110;
pub(super) const PROGRAMMED_IO_WINDOW_WORDS: usize = 40;

/// Discover the FlashRAM API bindings, [`FLASH_HOST_SYMBOLS`].
///
/// Never fails, for the same reason as the programmed-IO roles: a title with no
/// FlashRAM links none of these, and that is the correct answer rather than an
/// error. The command-issuing roles are resolved against the title's own
/// programmed-IO wrappers, so this takes them as inputs and returns nothing for
/// them when the wrappers are absent.
pub fn discover_flash_host_bindings(
    words: &[u32],
    va_start: u32,
    programmed_io: &[HostBinding],
) -> Vec<HostBinding> {
    probe_flash_host_bindings(words, va_start, programmed_io).0
}

pub(super) fn probe_flash_host_bindings(
    words: &[u32],
    va_start: u32,
    programmed_io: &[HostBinding],
) -> (Vec<HostBinding>, Vec<(HostBindingSymbol, Vec<u32>)>) {
    if !va_start.is_multiple_of(4) {
        return (Vec::new(), Vec::new());
    }
    let address_of = |symbol| {
        programmed_io
            .iter()
            .find(|binding| binding.symbol == symbol)
            .map(|binding| binding.vram)
    };

    let mut bindings = Vec::new();
    let mut ambiguities = Vec::new();
    let mut install = |symbol, width: usize, predicate: &dyn Fn(&[u32]) -> bool| {
        let mut candidates = (0..words.len())
            .filter_map(|sp_index| {
                let window = &words[sp_index..(sp_index + width).min(words.len())];
                if window.len() < 5 || !predicate(window) {
                    return None;
                }
                let entry_index = scheduled_prologue_entry(words, va_start, sp_index);
                va_start.checked_add(u32::try_from(entry_index).ok()?.checked_mul(4)?)
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable();
        candidates.dedup();
        let collapsed = collapse_overlapping_runs(&candidates);
        match collapsed.as_slice() {
            [vram] => bindings.push(HostBinding {
                symbol,
                vram: *vram,
            }),
            [] => {}
            _ => ambiguities.push((symbol, collapsed)),
        }
    };

    install(
        HostBindingSymbol::OsFlashInit,
        FLASH_INIT_WINDOW_WORDS,
        &is_flash_init,
    );
    if let (Some(epi_write), Some(epi_read)) = (
        address_of(HostBindingSymbol::OsEPiWriteIo),
        address_of(HostBindingSymbol::OsEPiReadIo),
    ) {
        install(
            HostBindingSymbol::OsFlashReadId,
            FLASH_READ_ID_WINDOW_WORDS,
            &|window: &[u32]| is_flash_read_id(window, epi_write),
        );
        install(
            HostBindingSymbol::OsFlashReadStatus,
            FLASH_READ_STATUS_WINDOW_WORDS,
            &|window: &[u32]| is_flash_read_status(window, epi_write, epi_read),
        );
        install(
            HostBindingSymbol::OsFlashClearStatus,
            FLASH_CLEAR_STATUS_WINDOW_WORDS,
            &|window: &[u32]| is_flash_clear_status(window, epi_write, epi_read),
        );
        install(
            HostBindingSymbol::OsFlashAllErase,
            FLASH_ALL_ERASE_WINDOW_WORDS,
            &|window: &[u32]| is_flash_all_erase(window, epi_write, epi_read),
        );
        install(
            HostBindingSymbol::OsFlashSectorErase,
            FLASH_SECTOR_ERASE_WINDOW_WORDS,
            &|window: &[u32]| is_flash_sector_erase(window, epi_write, epi_read),
        );
        install(
            HostBindingSymbol::OsFlashWriteBuffer,
            FLASH_WRITE_BUFFER_WINDOW_WORDS,
            &|window: &[u32]| is_flash_write_buffer(window, epi_write, epi_read),
        );
        install(
            HostBindingSymbol::OsFlashWriteArray,
            FLASH_WRITE_ARRAY_WINDOW_WORDS,
            &|window: &[u32]| is_flash_write_array(window, epi_write, epi_read),
        );
        install(
            HostBindingSymbol::OsFlashReadArray,
            FLASH_READ_ARRAY_WINDOW_WORDS,
            &|window: &[u32]| is_flash_read_array(window, epi_write, epi_read),
        );
    }
    bindings.sort_by_key(|binding| binding.symbol);
    ambiguities.sort_by_key(|(symbol, _)| *symbol);
    (bindings, ambiguities)
}

pub(super) struct ProgrammedIoProbeMatch {
    pub binding: HostBinding,
    pub callee_vram: u32,
    pub callee_words: u32,
}

/// Discover the optional programmed-IO host bindings,
/// [`PROGRAMMED_IO_HOST_SYMBOLS`].
///
/// Unlike [`discover_wm_block_runtime_host_bindings`] this never fails: a title
/// that does not link these routines returns an empty map, which is the correct
/// answer for an SRAM title rather than an error. Titles that do link them get
/// both, or -- for a build that links only one half -- just that one.
///
/// `osEPiWriteIo` and `osEPiReadIo` share one shape and are separated by the
/// raw routine each calls: the write half's callee ends in a store through the
/// device pointer, the read half's in a load followed by a store to the
/// caller's out-parameter. Both callees are validated as genuine PI device IO
/// by [`is_raw_epi_device_io`] before either address is reported, so a
/// same-shaped routine that forwards to something else cannot be installed.
///
/// Ambiguity is dropped rather than guessed. If either role matches more than
/// one address the role is omitted, because binding the wrong address would
/// redirect a guest call into an unrelated host shim.
pub fn discover_programmed_io_host_bindings(words: &[u32], va_start: u32) -> Vec<HostBinding> {
    probe_programmed_io_host_bindings(words, va_start)
        .0
        .into_iter()
        .map(|matched| matched.binding)
        .collect()
}

pub(super) fn probe_programmed_io_host_bindings(
    words: &[u32],
    va_start: u32,
) -> (
    Vec<ProgrammedIoProbeMatch>,
    Vec<(HostBindingSymbol, Vec<u32>)>,
) {
    /// Widest window the wrapper needs: prologue, three calls with their
    /// argument routing, and the epilogue.
    const WINDOW: usize = PROGRAMMED_IO_WINDOW_WORDS;
    /// The raw callee's `lw handle+12` sits well past its PI-status poll.
    const CALLEE_WINDOW: usize = 96;

    if !va_start.is_multiple_of(4) || words.len() < WINDOW {
        return (Vec::new(), Vec::new());
    }

    let callee_body = |target: u32| -> Option<(u32, &[u32])> {
        // `jal_field` yields the raw 26-bit instruction field, which is a WORD
        // address. Scale it to bytes before forming the segment-relative vram.
        let vram = (va_start & 0xf000_0000) | (target << 2);
        let index = usize::try_from(vram.checked_sub(va_start)?).ok()? / 4;
        (index < words.len()).then(|| (vram, &words[index..words.len().min(index + CALLEE_WINDOW)]))
    };

    let mut writes: Vec<(u32, u32, u32)> = Vec::new();
    let mut reads: Vec<(u32, u32, u32)> = Vec::new();
    for (index, window) in words.windows(WINDOW).enumerate() {
        let Some((_, raw, _)) = epi_io_wrapper_targets(window) else {
            continue;
        };
        let Some((callee_vram, body)) = callee_body(raw) else {
            continue;
        };
        if !is_raw_epi_device_io(body) {
            continue;
        }
        let Some(vram) = u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(4))
            .and_then(|offset| va_start.checked_add(offset))
        else {
            continue;
        };
        let callee_words = u32::try_from(body.len()).expect("callee window fits in u32");
        // The write half's raw routine stores the caller's data through the
        // device pointer; the read half's loads from it. That is the ABI
        // difference between the two, and the only thing distinguishing them.
        if raw_epi_device_io_is_write(body) {
            writes.push((vram, callee_vram, callee_words));
        } else {
            reads.push((vram, callee_vram, callee_words));
        }
    }

    let mut bindings = Vec::new();
    let mut ambiguities = Vec::new();
    for (symbol, entries) in [
        (HostBindingSymbol::OsEPiReadIo, reads),
        (HostBindingSymbol::OsEPiWriteIo, writes),
    ] {
        let mut candidates = entries.iter().map(|(vram, _, _)| *vram).collect::<Vec<_>>();
        candidates.sort_unstable();
        candidates.dedup();
        let collapsed = collapse_overlapping_runs(&candidates);
        match collapsed.as_slice() {
            [vram] => {
                let &(_, callee_vram, callee_words) = entries
                    .iter()
                    .find(|(candidate, _, _)| candidate == vram)
                    .expect("collapsed programmed-IO candidate came from entries");
                bindings.push(ProgrammedIoProbeMatch {
                    binding: HostBinding {
                        symbol,
                        vram: *vram,
                    },
                    callee_vram,
                    callee_words,
                });
            }
            [] => {}
            _ => ambiguities.push((symbol, collapsed)),
        }
    }
    bindings.sort_by_key(|matched| matched.binding.symbol);
    ambiguities.sort_by_key(|(symbol, _)| *symbol);
    (bindings, ambiguities)
}

/// Whether a validated raw EPI device routine is the WRITE half.
///
/// The two halves differ only in the direction of the single device access the
/// public routine performs: the write half stores the caller's `data` through
/// the uncached device pointer, the read half loads from it. Everything before
/// that access -- the PI-status poll, the domain-register publication, the
/// handle decode -- is identical in both.
fn raw_epi_device_io_is_write(words: &[u32]) -> bool {
    words
        .iter()
        .enumerate()
        .find_map(|(index, word)| {
            (op(*word) == 0x23 && imm(*word) == 12 && rs(*word) == 4).then_some(index)
        })
        .and_then(|index| {
            words[index + 1..words.len().min(index + 6)]
                .iter()
                .find(|word| op(**word) == 0x23 || op(**word) == 0x2b)
                .map(|word| op(*word) == 0x2b)
        })
        .unwrap_or(false)
}
