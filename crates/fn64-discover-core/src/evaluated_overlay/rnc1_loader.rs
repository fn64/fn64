//! Selector-driven RNC method 1 compressed overlay recovery from `boot`.
//!
//! Recognizes a general o32 loader function in `boot` that:
//! 1. Selects `(cart_dev_addr, dma_len)` from a finite set of constant
//!    selectors passed by direct `jal` callers in `boot`.
//! 2. Reads cartridge ROM into a temporary buffer via uniquely recognized
//!    `osPiStartDma(..., OS_READ, ...)` and waits synchronously via uniquely
//!    recognized `osRecvMesg(mq, ..., OS_MESG_BLOCK)` on the same queue.
//! 3. Guards a guest decoder call `(tmp_buf, dst_va)` behind an `"RNC"` header
//!    check (`lbu` offsets 0, 1, 2) and returns cleanly without post-decode
//!    writes to `dst_va`.
//! 4. Decodes each ROM stream with [`MaterializationEvaluatorV1::RncMethod1V1`]
//!    (checking header lengths and both stored CRC-16s while excluding trailing
//!    DMA padding), runs bounded guest execution of the decoder directly on
//!    each actual ROM DMA stream asserting byte-for-byte agreement with strict
//!    read/write authority and preserved callee-saved state, validates any
//!    shadowed-boot tail trim via [`validate_static_boot_tail_trim`], and
//!    admits guarded evaluated-overlay generations.

use super::EvaluatedOverlayV1;
use crate::{
    asm_emit::branch_target,
    banks::{validate_static_boot_tail_trim, BootRomSpan, OverlaySlice, BOOT_BANK},
    boot_capture::BootCaptureBankV1,
    facts::{
        BankBackingV1, Fact, FactDb, MaterializationEvaluatorV1, MaterializedImageSourceV1,
        ProofState, RomAddressSpace,
    },
    hardware_address::direct_mapped_physical_span,
    host_bindings::{discover_pi_start_dma_host_binding, discover_recv_mesg_host_binding},
    materialized_image::{evaluate_materialized_image_v1, MaterializedImageLimitsV1},
    pi_dma::normalize_cart_rom_device_address,
    resolve::written_gpr,
    NormalizedRom,
};
use fn64_cpu_runtime::{
    decode, set_read_observer, set_write_observer, BankId, BlockExit, DynamicMappedUnitCatalogV1,
    ExecutionKey, GuestPc, GuestReadEvent, GuestWriteEvent, Instruction, InstructionBudget, Rdram,
    ReadObserver, RecompContext, WriteObserver, WriterChannel, RDRAM_LEN,
};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

const RDRAM_KSEG0_START: u32 = 0x8000_0000;
const RDRAM_KSEG0_END: u32 = 0x8080_0000;
const MAX_PROLOGUE_SCAN_WORDS: usize = 128;
const MAX_CALLER_SLICE_WORDS: usize = 16;
const MAX_SYMBOLIC_STEPS: usize = 256;
const DECODER_PER_CALL_BUDGET: u32 = 65_536;
const DECODER_BASE_INSNS: u64 = 100_000;
const DECODER_INSNS_PER_BYTE: u64 = 512;
const MAX_DECODER_STREAM_INSNS: u64 = 256_000_000;
const SENTINEL_RETURN_PC: u32 = 0x807f_fffc;
const PROBE_STACK_BYTES: u32 = 0x0001_0000;
const MIN_TEMP_BUFFER_ALLOC_BYTES: u32 = 18;
const MAX_RNC_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const PROBE_GUARD_BYTES: usize = 64;
const PROBE_GUARD_BYTE: u8 = 0xa5;

/// Result of bounded `boot` RNC method 1 overlay admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootRnc1AdmissionV1 {
    pub stages: Vec<EvaluatedOverlayV1>,
    pub boot_trim_va_end: Option<u32>,
}

impl BootRnc1AdmissionV1 {
    fn empty() -> Self {
        Self {
            stages: Vec::new(),
            boot_trim_va_end: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SymVal {
    Const(u32),
    StackOffset(i32),
    TempBuf { id: u32, len: u32 },
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PiReadTransfer {
    rom_start: u32,
    dma_len: u32,
    buf_id: u32,
    mq: SymVal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectorArm {
    selector: u32,
    rom_start: u32,
    dma_len: u32,
    decoder_pc: u32,
    dst_va: u32,
}

#[derive(Clone, Debug)]
struct SymbolicOutcome {
    pi_transfer: Option<PiReadTransfer>,
    pi_completed: bool,
    header_bytes_checked: u8,
    decode_call: Option<(u32, u32)>,
    post_decode_dst_write: bool,
    clean_return: bool,
}

fn word_at(words: &[u32], base: u32, pc: u32) -> Option<u32> {
    let off = pc.checked_sub(base)?;
    if !off.is_multiple_of(4) {
        return None;
    }
    words.get((off / 4) as usize).copied()
}

fn direct_jal_target(word: u32, pc: u32) -> Option<u32> {
    if word >> 26 != 3 {
        return None;
    }
    Some((pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2))
}

fn direct_j_target(word: u32, pc: u32) -> Option<u32> {
    if word >> 26 != 2 {
        return None;
    }
    Some((pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2))
}

fn is_valid_overlay_base(va: u32) -> bool {
    (RDRAM_KSEG0_START..RDRAM_KSEG0_END).contains(&va) && va.is_multiple_of(4)
}

fn align_up_4(value: u32) -> Option<u32> {
    value.checked_add(3).map(|v| v & !3)
}

fn align_down_4(value: u32) -> u32 {
    value & !3
}

/// Find enclosing o32 function prologue `addiu $sp, $sp, -frame` above `site_idx`.
fn find_enclosing_prologue(words: &[u32], base: u32, site_idx: usize) -> Option<u32> {
    let min_idx = site_idx.saturating_sub(MAX_PROLOGUE_SCAN_WORDS);
    let mut idx = site_idx;
    while idx > min_idx {
        idx -= 1;
        let word = words[idx];
        // Do not cross a preceding function's return instruction.
        if word == 0x03e0_0008 && idx + 1 < site_idx {
            return None;
        }
        if let Instruction::Addiu {
            rt: 29,
            rs: 29,
            imm,
        }
        | Instruction::Addi {
            rt: 29,
            rs: 29,
            imm,
        } = decode(word)
        {
            if imm < 0 {
                let frame = i32::from(imm).unsigned_abs();
                if frame.is_multiple_of(8) && (16..=1024).contains(&frame) {
                    return Some(base + (idx as u32) * 4);
                }
            }
        }
    }
    None
}

/// Collect every direct branch, jump, and call target PC referenced anywhere in
/// `words`. Used conservatively by [`slice_caller_selector_a0`] so a straight-
/// line backwards slice never crosses an incoming branch target.
fn collect_control_targets(words: &[u32], base: u32) -> BTreeSet<u32> {
    let mut targets = BTreeSet::new();
    for (idx, &word) in words.iter().enumerate() {
        let pc = base.wrapping_add((idx as u32) * 4);
        let insn = decode(word);
        if let Some(target) = branch_target(pc, insn) {
            targets.insert(target);
        }
        if let Some(target) = direct_j_target(word, pc) {
            targets.insert(target);
        }
        if let Some(target) = direct_jal_target(word, pc) {
            targets.insert(target);
        }
    }
    targets
}

/// Slice the constant `$a0` selector passed to a direct `jal` at `call_idx`,
/// evaluating only the single-entry straight-line suffix ending at `call_idx`
/// followed by its delay slot `call_idx + 1`. Any incoming control target
/// between a definition and `call_idx` stops the slice so a bypassing branch
/// can never leak a non-dominating constant; every instruction conservatively
/// invalidates its destination GPR (or all non-zero GPRs if unknown).
fn slice_caller_selector_a0(
    words: &[u32],
    base: u32,
    call_idx: usize,
    control_targets: &BTreeSet<u32>,
) -> Option<u32> {
    let delay_word = *words.get(call_idx + 1)?;
    if decode(delay_word).is_prohibited_in_delay_slot() {
        return None;
    }
    let delay_pc = base.wrapping_add(((call_idx + 1) as u32) * 4);
    if control_targets.contains(&delay_pc) {
        return None;
    }

    // Walk backwards up to MAX_CALLER_SLICE_WORDS to find start of the
    // single-entry straight-line block ending at `call_idx`. Stop before
    // crossing any incoming branch/jump target (including `call_idx` itself)
    // or any earlier control transfer.
    let min_idx = call_idx.saturating_sub(MAX_CALLER_SLICE_WORDS);
    let mut start_idx = call_idx;
    while start_idx > min_idx {
        let cur_pc = base.wrapping_add((start_idx as u32) * 4);
        if control_targets.contains(&cur_pc) {
            break;
        }
        let prev_idx = start_idx - 1;
        if prev_idx > 0 && decode(words[prev_idx - 1]).has_delay_slot() {
            // `prev_idx` is the delay slot of an earlier control transfer; stop
            // right after it so we stay within the straight-line block.
            break;
        }
        if decode(words[prev_idx]).has_delay_slot() {
            break;
        }
        start_idx = prev_idx;
    }

    let mut regs = [None; 32];
    regs[0] = Some(0u32);
    let eval = |word: u32, regs: &mut [Option<u32>; 32]| {
        match decode(word) {
            Instruction::Nop => {}
            Instruction::Lui { rt, imm } => {
                if rt != 0 {
                    regs[rt as usize] = Some(u32::from(imm) << 16);
                }
            }
            Instruction::Addiu { rt, rs, imm } | Instruction::Addi { rt, rs, imm } => {
                if rt != 0 {
                    regs[rt as usize] = regs[rs as usize]
                        .map(|v| v.wrapping_add_signed(i32::from(imm)));
                }
            }
            Instruction::Ori { rt, rs, imm } => {
                if rt != 0 {
                    regs[rt as usize] = regs[rs as usize].map(|v| v | u32::from(imm));
                }
            }
            Instruction::Andi { rt, rs, imm } => {
                if rt != 0 {
                    regs[rt as usize] = regs[rs as usize].map(|v| v & u32::from(imm));
                }
            }
            Instruction::Xori { rt, rs, imm } => {
                if rt != 0 {
                    regs[rt as usize] = regs[rs as usize].map(|v| v ^ u32::from(imm));
                }
            }
            Instruction::Slti { rt, rs, imm } => {
                if rt != 0 {
                    regs[rt as usize] =
                        regs[rs as usize].map(|v| u32::from((v as i32) < i32::from(imm)));
                }
            }
            Instruction::Sltiu { rt, rs, imm } => {
                if rt != 0 {
                    regs[rt as usize] =
                        regs[rs as usize].map(|v| u32::from(v < (i32::from(imm) as u32)));
                }
            }
            Instruction::Addu { rd, rs, rt } | Instruction::Add { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (Some(a), Some(b)) => Some(a.wrapping_add(b)),
                        _ => None,
                    };
                }
            }
            Instruction::Or { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (Some(a), Some(b)) => Some(a | b),
                        _ => None,
                    };
                }
            }
            Instruction::And { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (Some(a), Some(b)) => Some(a & b),
                        _ => None,
                    };
                }
            }
            Instruction::Xor { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (Some(a), Some(b)) => Some(a ^ b),
                        _ => None,
                    };
                }
            }
            Instruction::Nor { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (Some(a), Some(b)) => Some(!(a | b)),
                        _ => None,
                    };
                }
            }
            Instruction::Subu { rd, rs, rt } | Instruction::Sub { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (Some(a), Some(b)) => Some(a.wrapping_sub(b)),
                        _ => None,
                    };
                }
            }
            Instruction::Slt { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (Some(a), Some(b)) => Some(u32::from((a as i32) < (b as i32))),
                        _ => None,
                    };
                }
            }
            Instruction::Sltu { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (Some(a), Some(b)) => Some(u32::from(a < b)),
                        _ => None,
                    };
                }
            }
            Instruction::Sll { rd, rt, sa } => {
                if rd != 0 {
                    regs[rd as usize] = regs[rt as usize].map(|v| v << sa);
                }
            }
            Instruction::Srl { rd, rt, sa } => {
                if rd != 0 {
                    regs[rd as usize] = regs[rt as usize].map(|v| v >> sa);
                }
            }
            Instruction::Sra { rd, rt, sa } => {
                if rd != 0 {
                    regs[rd as usize] = regs[rt as usize].map(|v| ((v as i32) >> sa) as u32);
                }
            }
            Instruction::Sllv { rd, rt, rs } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rt as usize], regs[rs as usize]) {
                        (Some(v), Some(s)) => Some(v << (s & 0x1f)),
                        _ => None,
                    };
                }
            }
            Instruction::Srlv { rd, rt, rs } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rt as usize], regs[rs as usize]) {
                        (Some(v), Some(s)) => Some(v >> (s & 0x1f)),
                        _ => None,
                    };
                }
            }
            Instruction::Srav { rd, rt, rs } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rt as usize], regs[rs as usize]) {
                        (Some(v), Some(s)) => Some(((v as i32) >> (s & 0x1f)) as u32),
                        _ => None,
                    };
                }
            }
            Instruction::Sw { .. }
            | Instruction::Sh { .. }
            | Instruction::Sb { .. }
            | Instruction::Swl { .. }
            | Instruction::Swr { .. }
            | Instruction::Sd { .. }
            | Instruction::Sdl { .. }
            | Instruction::Sdr { .. }
            | Instruction::Swc1 { .. }
            | Instruction::Sdc1 { .. }
            | Instruction::Cache { .. }
            | Instruction::Sync => {}
            Instruction::Unknown { .. } => {
                for slot in &mut regs[1..] {
                    *slot = None;
                }
            }
            _ => {
                // Conservatively invalidate the written destination GPR, or all
                // non-zero GPRs if the instruction's write set is unknown.
                if let Some(dst) = written_gpr(word) {
                    if dst != 0 {
                        regs[dst as usize] = None;
                    }
                } else {
                    for slot in &mut regs[1..] {
                        *slot = None;
                    }
                }
            }
        }
        regs[0] = Some(0);
    };

    for &word in &words[start_idx..call_idx] {
        eval(word, &mut regs);
    }
    // `jal` writes `$ra = call_pc + 8` before its delay slot executes.
    let call_pc = base.wrapping_add((call_idx as u32) * 4);
    regs[31] = Some(call_pc.wrapping_add(8));
    eval(delay_word, &mut regs);
    regs[4]
}

fn clobber_caller_saved(regs: &mut [SymVal; 32], v0_value: SymVal) {
    for r in [1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25] {
        regs[r] = SymVal::Unknown;
    }
    regs[2] = v0_value;
    regs[0] = SymVal::Const(0);
}

#[allow(clippy::too_many_arguments)]
fn exec_non_control_sym(
    word: u32,
    regs: &mut [SymVal; 32],
    stack: &mut BTreeMap<i32, SymVal>,
    rom: &[u8],
    pi_transfer: Option<PiReadTransfer>,
    pi_completed: bool,
    header_override: Option<[u8; 4]>,
    header_bytes_checked: &mut u8,
    decode_call: Option<(u32, u32)>,
    post_decode_dst_write: &mut bool,
) -> bool {
    let insn = decode(word);
    if insn.is_prohibited_in_delay_slot() {
        return false;
    }
    match insn {
        Instruction::Nop => {}
        Instruction::Lui { rt, imm } => {
            if rt != 0 {
                regs[rt as usize] = SymVal::Const(u32::from(imm) << 16);
            }
        }
        Instruction::Addiu { rt, rs, imm } | Instruction::Addi { rt, rs, imm } => {
            if rt != 0 {
                regs[rt as usize] = match regs[rs as usize] {
                    SymVal::Const(v) => SymVal::Const(v.wrapping_add_signed(i32::from(imm))),
                    SymVal::StackOffset(off) => off
                        .checked_add(i32::from(imm))
                        .map_or(SymVal::Unknown, SymVal::StackOffset),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Ori { rt, rs, imm } => {
            if rt != 0 {
                regs[rt as usize] = match regs[rs as usize] {
                    SymVal::Const(v) => SymVal::Const(v | u32::from(imm)),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Andi { rt, rs, imm } => {
            if rt != 0 {
                regs[rt as usize] = match regs[rs as usize] {
                    SymVal::Const(v) => SymVal::Const(v & u32::from(imm)),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Xori { rt, rs, imm } => {
            if rt != 0 {
                regs[rt as usize] = match regs[rs as usize] {
                    SymVal::Const(v) => SymVal::Const(v ^ u32::from(imm)),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Slti { rt, rs, imm } => {
            if rt != 0 {
                regs[rt as usize] = match regs[rs as usize] {
                    SymVal::Const(v) => SymVal::Const(u32::from((v as i32) < i32::from(imm))),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Sltiu { rt, rs, imm } => {
            if rt != 0 {
                regs[rt as usize] = match regs[rs as usize] {
                    SymVal::Const(v) => {
                        SymVal::Const(u32::from(v < (i32::from(imm) as u32)))
                    }
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Addu { rd, rs, rt } | Instruction::Add { rd, rs, rt } => {
            if rd != 0 {
                regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                    (SymVal::Const(a), SymVal::Const(b)) => SymVal::Const(a.wrapping_add(b)),
                    (val, SymVal::Const(0)) | (SymVal::Const(0), val) => val,
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Or { rd, rs, rt } => {
            if rd != 0 {
                regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                    (SymVal::Const(a), SymVal::Const(b)) => SymVal::Const(a | b),
                    (val, SymVal::Const(0)) | (SymVal::Const(0), val) => val,
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Subu { rd, rs, rt } | Instruction::Sub { rd, rs, rt } => {
            if rd != 0 {
                regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                    (SymVal::Const(a), SymVal::Const(b)) => SymVal::Const(a.wrapping_sub(b)),
                    (val, SymVal::Const(0)) => val,
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::And { rd, rs, rt } => {
            if rd != 0 {
                regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                    (SymVal::Const(a), SymVal::Const(b)) => SymVal::Const(a & b),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Xor { rd, rs, rt } => {
            if rd != 0 {
                regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                    (SymVal::Const(a), SymVal::Const(b)) => SymVal::Const(a ^ b),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Sll { rd, rt, sa } => {
            if rd != 0 {
                regs[rd as usize] = match regs[rt as usize] {
                    SymVal::Const(v) => SymVal::Const(v << sa),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Srl { rd, rt, sa } => {
            if rd != 0 {
                regs[rd as usize] = match regs[rt as usize] {
                    SymVal::Const(v) => SymVal::Const(v >> sa),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Sra { rd, rt, sa } => {
            if rd != 0 {
                regs[rd as usize] = match regs[rt as usize] {
                    SymVal::Const(v) => SymVal::Const(((v as i32) >> sa) as u32),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Slt { rd, rs, rt } => {
            if rd != 0 {
                regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                    (SymVal::Const(a), SymVal::Const(b)) => {
                        SymVal::Const(u32::from((a as i32) < (b as i32)))
                    }
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Sltu { rd, rs, rt } => {
            if rd != 0 {
                regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                    (SymVal::Const(a), SymVal::Const(b)) => SymVal::Const(u32::from(a < b)),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Sw { rt, base, off } => match regs[base as usize] {
            SymVal::StackOffset(sp_off) => {
                if let Some(slot) = sp_off.checked_add(i32::from(off)) {
                    stack.insert(slot, regs[rt as usize]);
                } else {
                    return false;
                }
            }
            SymVal::Const(addr) => {
                let target = addr.wrapping_add_signed(i32::from(off));
                if let Some((_, dst_va)) = decode_call {
                    if target >= dst_va {
                        *post_decode_dst_write = true;
                    }
                }
            }
            SymVal::TempBuf { .. } => {
                // Writing into the DMA buffer would invalidate provenance of
                // the loaded ROM header/payload.
                if pi_completed && decode_call.is_none() {
                    return false;
                }
            }
            SymVal::Unknown => {
                if decode_call.is_some() {
                    *post_decode_dst_write = true;
                }
            }
        },
        Instruction::Sh { base, off, .. } | Instruction::Sb { base, off, .. } => {
            match regs[base as usize] {
                SymVal::StackOffset(sp_off) => {
                    if let Some(slot) = sp_off.checked_add(i32::from(off)) {
                        stack.remove(&(slot & !3));
                    }
                }
                SymVal::Const(addr) => {
                    let target = addr.wrapping_add_signed(i32::from(off));
                    if let Some((_, dst_va)) = decode_call {
                        if target >= dst_va {
                            *post_decode_dst_write = true;
                        }
                    }
                }
                SymVal::TempBuf { .. } => {
                    if pi_completed && decode_call.is_none() {
                        return false;
                    }
                }
                SymVal::Unknown => {
                    if decode_call.is_some() {
                        *post_decode_dst_write = true;
                    }
                }
            }
        }
        Instruction::Lw { rt, base, off } => {
            if rt != 0 {
                regs[rt as usize] = match regs[base as usize] {
                    SymVal::StackOffset(sp_off) => sp_off
                        .checked_add(i32::from(off))
                        .and_then(|slot| stack.get(&slot).copied())
                        .unwrap_or(SymVal::Unknown),
                    _ => SymVal::Unknown,
                };
            }
        }
        Instruction::Lbu { rt, base, off } => {
            if rt != 0 {
                let mut loaded = SymVal::Unknown;
                if pi_completed {
                    if let (Some(pi), SymVal::TempBuf { id, .. }) =
                        (pi_transfer, regs[base as usize])
                    {
                        if id == pi.buf_id && (0..4).contains(&off) {
                            let idx = off as usize;
                            let byte = match header_override {
                                Some(ov) => Some(ov[idx]),
                                None => rom.get(pi.rom_start as usize + idx).copied(),
                            };
                            if let Some(b) = byte {
                                *header_bytes_checked |= 1u8 << idx;
                                loaded = SymVal::Const(u32::from(b));
                            }
                        }
                    }
                }
                regs[rt as usize] = loaded;
            }
        }
        Instruction::Lb { rt, .. } | Instruction::Lh { rt, .. } | Instruction::Lhu { rt, .. } => {
            if rt != 0 {
                regs[rt as usize] = SymVal::Unknown;
            }
        }
        _ => return false,
    }
    regs[0] = SymVal::Const(0);
    true
}

#[allow(clippy::too_many_arguments)]
fn simulate_loader_for_selector(
    words: &[u32],
    base: u32,
    rom: &[u8],
    loader_entry: u32,
    selector: u32,
    pi_vram: u32,
    recv_vram: u32,
    header_override: Option<[u8; 4]>,
) -> Option<SymbolicOutcome> {
    let mut regs = [SymVal::Unknown; 32];
    regs[0] = SymVal::Const(0);
    regs[4] = SymVal::Const(selector);
    regs[29] = SymVal::StackOffset(0);
    regs[31] = SymVal::Const(SENTINEL_RETURN_PC);
    let mut stack = BTreeMap::<i32, SymVal>::new();

    let mut visited = BTreeSet::new();
    let mut pc = loader_entry;
    let mut next_buf_id = 1u32;
    let mut pi_transfer: Option<PiReadTransfer> = None;
    let mut pi_completed = false;
    let mut header_bytes_checked = 0u8;
    let mut decode_call: Option<(u32, u32)> = None;
    let mut post_decode_dst_write = false;
    let mut clean_return = false;

    for _ in 0..MAX_SYMBOLIC_STEPS {
        if !visited.insert(pc) {
            // Loader must be acyclic; loops fail closed.
            return None;
        }
        let word = word_at(words, base, pc)?;
        let insn = decode(word);
        match insn {
            Instruction::Beq { rs, rt, off }
            | Instruction::Bne { rs, rt, off }
            | Instruction::Beql { rs, rt, off }
            | Instruction::Bnel { rs, rt, off } => {
                let (SymVal::Const(a), SymVal::Const(b)) = (regs[rs as usize], regs[rt as usize])
                else {
                    return None;
                };
                let taken = match insn {
                    Instruction::Beq { .. } | Instruction::Beql { .. } => a == b,
                    Instruction::Bne { .. } | Instruction::Bnel { .. } => a != b,
                    _ => return None,
                };
                let is_likely = matches!(insn, Instruction::Beql { .. } | Instruction::Bnel { .. });
                let delay = word_at(words, base, pc.checked_add(4)?)?;
                if !is_likely || taken {
                    if !exec_non_control_sym(
                        delay,
                        &mut regs,
                        &mut stack,
                        rom,
                        pi_transfer,
                        pi_completed,
                        header_override,
                        &mut header_bytes_checked,
                        decode_call,
                        &mut post_decode_dst_write,
                    ) {
                        return None;
                    }
                }
                pc = if taken {
                    pc.checked_add(4)?
                        .wrapping_add_signed(i32::from(off) << 2)
                } else {
                    pc.checked_add(8)?
                };
            }
            Instruction::Blez { rs, off }
            | Instruction::Bgtz { rs, off }
            | Instruction::Bltz { rs, off }
            | Instruction::Bgez { rs, off } => {
                let SymVal::Const(a) = regs[rs as usize] else {
                    return None;
                };
                let sa = a as i32;
                let taken = match insn {
                    Instruction::Blez { .. } => sa <= 0,
                    Instruction::Bgtz { .. } => sa > 0,
                    Instruction::Bltz { .. } => sa < 0,
                    Instruction::Bgez { .. } => sa >= 0,
                    _ => return None,
                };
                let delay = word_at(words, base, pc.checked_add(4)?)?;
                if !exec_non_control_sym(
                    delay,
                    &mut regs,
                    &mut stack,
                    rom,
                    pi_transfer,
                    pi_completed,
                    header_override,
                    &mut header_bytes_checked,
                    decode_call,
                    &mut post_decode_dst_write,
                ) {
                    return None;
                }
                pc = if taken {
                    pc.checked_add(4)?
                        .wrapping_add_signed(i32::from(off) << 2)
                } else {
                    pc.checked_add(8)?
                };
            }
            Instruction::J { .. } => {
                let target = direct_j_target(word, pc)?;
                let delay = word_at(words, base, pc.checked_add(4)?)?;
                if !exec_non_control_sym(
                    delay,
                    &mut regs,
                    &mut stack,
                    rom,
                    pi_transfer,
                    pi_completed,
                    header_override,
                    &mut header_bytes_checked,
                    decode_call,
                    &mut post_decode_dst_write,
                ) {
                    return None;
                }
                pc = target;
            }
            Instruction::Jal { .. } => {
                let target = direct_jal_target(word, pc)?;
                let delay = word_at(words, base, pc.checked_add(4)?)?;
                // `jal` writes `$ra = pc + 8` before its delay slot executes.
                regs[31] = SymVal::Const(pc.wrapping_add(8));
                if !exec_non_control_sym(
                    delay,
                    &mut regs,
                    &mut stack,
                    rom,
                    pi_transfer,
                    pi_completed,
                    header_override,
                    &mut header_bytes_checked,
                    decode_call,
                    &mut post_decode_dst_write,
                ) {
                    return None;
                }
                if target == pi_vram {
                    if pi_transfer.is_some() {
                        return None;
                    }
                    let SymVal::StackOffset(sp_off) = regs[29] else {
                        return None;
                    };
                    // `osPiStartDma(mb, prio, dir, devAddr, vAddr, nbytes, mq)`
                    // dir = $a2 == 0 (OS_READ), devAddr = $a3.
                    if regs[6] != SymVal::Const(0) {
                        return None;
                    }
                    let SymVal::Const(dev_addr) = regs[7] else {
                        return None;
                    };
                    let vaddr_slot = sp_off.checked_add(16)?;
                    let nbytes_slot = sp_off.checked_add(20)?;
                    let mq_slot = sp_off.checked_add(24)?;
                    let SymVal::Const(dma_len) = stack.get(&nbytes_slot).copied()? else {
                        return None;
                    };
                    let rom_len = u32::try_from(rom.len()).ok()?;
                    let (rom_start, _rom_end) =
                        normalize_cart_rom_device_address(dev_addr, dma_len, rom_len)?;
                    if dma_len < MIN_TEMP_BUFFER_ALLOC_BYTES {
                        return None;
                    }
                    let buf_id = match stack.get(&vaddr_slot).copied()? {
                        SymVal::TempBuf { id, len } if dma_len <= len => id,
                        _ => return None,
                    };
                    let mq = stack.get(&mq_slot).copied()?;
                    if !matches!(mq, SymVal::Const(_) | SymVal::StackOffset(_)) {
                        return None;
                    }
                    pi_transfer = Some(PiReadTransfer {
                        rom_start,
                        dma_len,
                        buf_id,
                        mq,
                    });
                    clobber_caller_saved(&mut regs, SymVal::Const(0));
                } else if target == recv_vram {
                    let pi = pi_transfer?;
                    if pi_completed {
                        return None;
                    }
                    // `osRecvMesg(mq, msg, OS_MESG_BLOCK=1)`
                    if regs[4] != pi.mq || regs[6] != SymVal::Const(1) {
                        return None;
                    }
                    pi_completed = true;
                    clobber_caller_saved(&mut regs, SymVal::Const(0));
                } else if pi_completed
                    && (header_bytes_checked & 0b111) == 0b111
                    && decode_call.is_none()
                    && matches!(regs[4], SymVal::TempBuf { id, .. } if pi_transfer.is_some_and(|pi| pi.buf_id == id))
                    && matches!(regs[5], SymVal::Const(dst) if is_valid_overlay_base(dst))
                {
                    let SymVal::Const(dst_va) = regs[5] else {
                        return None;
                    };
                    // Ensure `target` is inside `boot`.
                    word_at(words, base, target)?;
                    decode_call = Some((target, dst_va));
                    clobber_caller_saved(&mut regs, SymVal::Unknown);
                } else {
                    if let Some((_, dst_va)) = decode_call {
                        // A second copy/clear touching `dst_va` after decode
                        // would invalidate the decoded overlay bytes.
                        if regs[4] == SymVal::Const(dst_va) || regs[5] == SymVal::Const(dst_va) {
                            post_decode_dst_write = true;
                        }
                    }
                    let ret = if pi_transfer.is_none() {
                        match regs[4] {
                            SymVal::Const(len) if len >= MIN_TEMP_BUFFER_ALLOC_BYTES => {
                                let id = next_buf_id;
                                next_buf_id = next_buf_id.saturating_add(1);
                                SymVal::TempBuf { id, len }
                            }
                            _ => SymVal::Unknown,
                        }
                    } else {
                        SymVal::Unknown
                    };
                    clobber_caller_saved(&mut regs, ret);
                }
                pc = pc.checked_add(8)?;
            }
            Instruction::Jr { rs } => {
                let target_val = regs[rs as usize];
                let delay = word_at(words, base, pc.checked_add(4)?)?;
                if !exec_non_control_sym(
                    delay,
                    &mut regs,
                    &mut stack,
                    rom,
                    pi_transfer,
                    pi_completed,
                    header_override,
                    &mut header_bytes_checked,
                    decode_call,
                    &mut post_decode_dst_write,
                ) {
                    return None;
                }
                if rs == 31
                    && target_val == SymVal::Const(SENTINEL_RETURN_PC)
                    && regs[29] == SymVal::StackOffset(0)
                {
                    clean_return = true;
                    break;
                }
                return None;
            }
            _ => {
                if !exec_non_control_sym(
                    word,
                    &mut regs,
                    &mut stack,
                    rom,
                    pi_transfer,
                    pi_completed,
                    header_override,
                    &mut header_bytes_checked,
                    decode_call,
                    &mut post_decode_dst_write,
                ) {
                    return None;
                }
                pc = pc.checked_add(4)?;
            }
        }
    }

    Some(SymbolicOutcome {
        pi_transfer,
        pi_completed,
        header_bytes_checked,
        decode_call,
        post_decode_dst_write,
        clean_return,
    })
}

/// Analyze one candidate loader function and return its verified selector arms
/// if and only if every direct caller passes a constant selector, every arm
/// executes the full PI-DMA + blocking `osRecvMesg` + `"RNC"` format check +
/// decoder call + clean return sequence, and mutating any of bytes `0..3` of
/// the `"RNC"` header diverts execution away from `decoder_pc`.
fn analyze_rnc1_loader(
    words: &[u32],
    base: u32,
    rom: &[u8],
    loader_entry: u32,
    pi_vram: u32,
    recv_vram: u32,
) -> Option<Vec<SelectorArm>> {
    // Gather every direct `jal loader_entry` in `boot`.
    let control_targets = collect_control_targets(words, base);
    let mut called_selectors = BTreeSet::new();
    let mut call_count = 0usize;
    for (idx, &word) in words.iter().enumerate() {
        let pc = base + (idx as u32) * 4;
        if direct_jal_target(word, pc) == Some(loader_entry) {
            call_count += 1;
            let selector = slice_caller_selector_a0(words, base, idx, &control_targets)?;
            called_selectors.insert(selector);
        }
    }
    if call_count == 0 || called_selectors.is_empty() {
        return None;
    }

    let mut arms = Vec::with_capacity(called_selectors.len());
    for selector in called_selectors {
        let outcome = simulate_loader_for_selector(
            words,
            base,
            rom,
            loader_entry,
            selector,
            pi_vram,
            recv_vram,
            None,
        )?;
        if !outcome.clean_return
            || !outcome.pi_completed
            || outcome.post_decode_dst_write
            || (outcome.header_bytes_checked & 0b111) != 0b111
        {
            return None;
        }
        let pi = outcome.pi_transfer?;
        let (decoder_pc, dst_va) = outcome.decode_call?;

        // Prove the `"RNC"` header check actually gates `decoder_pc`: mutating
        // any of bytes 0, 1, or 2 must divert execution away from `decoder_pc`.
        let real_hdr = rom.get(pi.rom_start as usize..pi.rom_start as usize + 4)?;
        if &real_hdr[..3] != b"RNC" {
            return None;
        }
        for mutate_idx in 0..3 {
            let mut mutated = [real_hdr[0], real_hdr[1], real_hdr[2], real_hdr[3]];
            mutated[mutate_idx] ^= 0x01;
            let alt = simulate_loader_for_selector(
                words,
                base,
                rom,
                loader_entry,
                selector,
                pi_vram,
                recv_vram,
                Some(mutated),
            )?;
            if alt.decode_call.is_some() {
                return None;
            }
        }

        arms.push(SelectorArm {
            selector,
            rom_start: pi.rom_start,
            dma_len: pi.dma_len,
            decoder_pc,
            dst_va,
        });
    }
    Some(arms)
}

struct ProbeBounds {
    code_start: u32,
    code_end: u32,
    src_start: u32,
    src_end: u32,
    dst_start: u32,
    dst_end: u32,
    stack_start: u32,
    stack_end: u32,
    active: bool,
    violation: bool,
    dst_written: Vec<u8>,
    dst_written_count: usize,
}

impl ProbeBounds {
    fn contains(start: u32, end: u32, off: u32, len: u32) -> bool {
        let Some(req_end) = off.checked_add(len) else {
            return false;
        };
        len > 0 && off >= start && req_end <= end
    }

    fn allow_read(&self, off: u32, len: u32) -> bool {
        Self::contains(self.code_start, self.code_end, off, len)
            || Self::contains(self.src_start, self.src_end, off, len)
            || Self::contains(self.dst_start, self.dst_end, off, len)
            || Self::contains(self.stack_start, self.stack_end, off, len)
    }

    fn allow_write(&self, off: u32, len: u32) -> bool {
        !Self::contains(self.code_start, self.code_end, off, len)
            && (Self::contains(self.dst_start, self.dst_end, off, len)
                || Self::contains(self.stack_start, self.stack_end, off, len))
    }

    fn mark_dst_written(&mut self, rel_off: u32, len: u32) {
        let start = rel_off as usize;
        let end = start.saturating_add(len as usize);
        for idx in start..end {
            if let Some(slot) = self.dst_written.get_mut(idx >> 3) {
                let mask = 1u8 << (idx & 7);
                if (*slot & mask) == 0 {
                    *slot |= mask;
                    self.dst_written_count += 1;
                }
            }
        }
    }
}

thread_local! {
    static PROBE_BOUNDS: RefCell<Option<ProbeBounds>> = const { RefCell::new(None) };
}

fn probe_observe_read(event: GuestReadEvent) {
    PROBE_BOUNDS.with(|cell| {
        if let Some(bounds) = cell.borrow_mut().as_mut() {
            if !bounds.active {
                return;
            }
            if !bounds.allow_read(event.physical_offset, event.len) {
                bounds.violation = true;
            }
        }
    });
}

fn probe_observe_write(event: GuestWriteEvent) {
    PROBE_BOUNDS.with(|cell| {
        if let Some(bounds) = cell.borrow_mut().as_mut() {
            if !bounds.active {
                return;
            }
            let (off, len) = event.range();
            if event.channel() != WriterChannel::CpuInstructionStore
                || !bounds.allow_write(off, len)
            {
                bounds.violation = true;
                return;
            }
            if ProbeBounds::contains(bounds.dst_start, bounds.dst_end, off, len) {
                bounds.mark_dst_written(off - bounds.dst_start, len);
            }
        }
    });
}

struct SilentObserverGuard {
    prev_read: Option<ReadObserver>,
    prev_write: Option<WriteObserver>,
}

impl SilentObserverGuard {
    fn install() -> Self {
        let prev_read = set_read_observer(None);
        let prev_write = set_write_observer(None);
        Self {
            prev_read,
            prev_write,
        }
    }
}

impl Drop for SilentObserverGuard {
    fn drop(&mut self) {
        set_read_observer(self.prev_read);
        set_write_observer(self.prev_write);
    }
}

struct ProbeObserverGuard {
    prev_read: Option<ReadObserver>,
    prev_write: Option<WriteObserver>,
}

impl ProbeObserverGuard {
    fn install(bounds: ProbeBounds) -> Option<Self> {
        let ok = PROBE_BOUNDS.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_some() {
                return false;
            }
            *slot = Some(bounds);
            true
        });
        if !ok {
            return None;
        }
        let prev_read = set_read_observer(Some(probe_observe_read));
        let prev_write = set_write_observer(Some(probe_observe_write));
        Some(Self {
            prev_read,
            prev_write,
        })
    }

    fn begin_execution(&self) {
        PROBE_BOUNDS.with(|cell| {
            if let Some(bounds) = cell.borrow_mut().as_mut() {
                bounds.active = true;
            }
        });
    }

    fn finish_execution(&self) -> (bool, usize) {
        PROBE_BOUNDS.with(|cell| match cell.borrow_mut().as_mut() {
            Some(bounds) => {
                bounds.active = false;
                (bounds.violation, bounds.dst_written_count)
            }
            None => (true, 0),
        })
    }

    fn had_violation(&self) -> bool {
        PROBE_BOUNDS.with(|cell| cell.borrow().as_ref().is_none_or(|b| b.violation))
    }
}

impl Drop for ProbeObserverGuard {
    fn drop(&mut self) {
        set_read_observer(self.prev_read);
        set_write_observer(self.prev_write);
        PROBE_BOUNDS.with(|cell| *cell.borrow_mut() = None);
    }
}

fn align_up_page(value: u32) -> Option<u32> {
    value.checked_add(0x0fff).map(|v| v & !0x0fff)
}

fn align_down_page(value: u32) -> u32 {
    value & !0x0fff
}

fn find_disjoint_scratch_region(occupied: &[(u32, u32)], limit: u32, needed: u32) -> Option<u32> {
    const MIN_SCRATCH_PA: u32 = 0x0000_1000;
    if needed == 0 || limit <= MIN_SCRATCH_PA {
        return None;
    }
    let mut intervals: Vec<(u32, u32)> = occupied
        .iter()
        .copied()
        .filter(|&(s, e)| s < e)
        .collect();
    intervals.sort_unstable();

    let mut cursor = MIN_SCRATCH_PA;
    for (start, end) in intervals {
        if start > cursor && start.saturating_sub(cursor) >= needed && cursor.checked_add(needed)? <= limit {
            return Some(cursor);
        }
        if end > cursor {
            cursor = end;
        }
    }
    if limit > cursor && limit.saturating_sub(cursor) >= needed {
        Some(cursor)
    } else {
        None
    }
}

fn install_rdram_bytes(mem: &mut Rdram<'_>, start: u32, bytes: &[u8]) {
    for (offset, &byte) in bytes.iter().enumerate() {
        mem.store_b(
            0xffff_ffff_8000_0000 | u64::from(start + offset as u32),
            u32::from(byte),
        );
    }
}

fn install_rdram_fill(mem: &mut Rdram<'_>, start: u32, len: u32, value: u8) {
    let val = u32::from(value);
    for offset in 0..len {
        mem.store_b(0xffff_ffff_8000_0000 | u64::from(start + offset), val);
    }
}

fn read_rdram_bytes(mem: &Rdram<'_>, start: u32, len: u32) -> Vec<u8> {
    (0..len)
        .map(|offset| mem.load_bu(0xffff_ffff_8000_0000 | u64::from(start + offset)))
        .collect()
}

struct GuestRnc1StreamCheck<'a> {
    decoder_pc: u32,
    dst_va: u32,
    dma_bytes: &'a [u8],
    expected_bytes: &'a [u8],
}

/// Run bounded guest RNC-1 verification for `streams` on an isolated scoped
/// thread so the caller thread's execution host (read/write observers,
/// executable-write boundary observer, write-epoch tokens, and pending
/// boundaries) is never observed or mutated.
fn verify_guest_rnc1_streams_isolated(
    boot_va_start: u32,
    boot_bytes: &[u8],
    streams: &[GuestRnc1StreamCheck<'_>],
) -> Result<(), String> {
    std::thread::scope(|scope| {
        match scope
            .spawn(|| {
                let mut verifier = GuestRnc1DecoderVerifier::new(boot_va_start, boot_bytes)?;
                for stream in streams {
                    verifier.verify_stream(
                        stream.decoder_pc,
                        stream.dst_va,
                        stream.dma_bytes,
                        stream.expected_bytes,
                    )?;
                }
                Ok(())
            })
            .join()
        {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// Bounded clean-room guest execution harness that runs a candidate guest
/// RNC method 1 decoder `(a0 = src, a1 = dst_va)` directly on each actual ROM
/// DMA stream into its actual destination address `dst_va`, asserting
/// byte-for-byte agreement with `expected_bytes`, complete byte-write coverage
/// across `[dst_va, dst_va + expected_bytes.len())`, strict read/write
/// authority, untouched guard bands, and preserved callee-saved registers.
struct GuestRnc1DecoderVerifier<'a> {
    boot_va_start: u32,
    boot_va_end: u32,
    boot_phys_start: u32,
    boot_phys_end: u32,
    boot_bytes: &'a [u8],
    rdram_backing: Vec<u8>,
    catalog: DynamicMappedUnitCatalogV1,
}

impl<'a> GuestRnc1DecoderVerifier<'a> {
    fn new(boot_va_start: u32, boot_bytes: &'a [u8]) -> Result<Self, String> {
        let boot_len = u32::try_from(boot_bytes.len()).map_err(|_| "boot len overflow")?;
        let boot_va_end = boot_va_start
            .checked_add(boot_len)
            .filter(|&end| end > boot_va_start)
            .ok_or_else(|| "boot span overflow".to_owned())?;
        let boot_phys = direct_mapped_physical_span(boot_va_start, boot_va_end)
            .ok_or_else(|| "boot not direct mapped".to_owned())?;
        if (boot_phys.end as usize) > RDRAM_LEN {
            return Err("boot exceeds RDRAM".into());
        }

        let mut rdram_backing = vec![0u8; RDRAM_LEN];
        {
            let _silent = SilentObserverGuard::install();
            let mut init_mem = Rdram::new(&mut rdram_backing);
            install_rdram_bytes(&mut init_mem, boot_phys.start, boot_bytes);
        }

        Ok(Self {
            boot_va_start,
            boot_va_end,
            boot_phys_start: boot_phys.start,
            boot_phys_end: boot_phys.end,
            boot_bytes,
            rdram_backing,
            catalog: DynamicMappedUnitCatalogV1::new_linked(),
        })
    }

    fn verify_stream(
        &mut self,
        decoder_pc: u32,
        dst_va: u32,
        dma_bytes: &[u8],
        expected_bytes: &[u8],
    ) -> Result<(), String> {
        if !is_valid_overlay_base(dst_va) {
            return Err(format!("invalid overlay dst_va 0x{dst_va:08x}"));
        }
        let src_len = u32::try_from(dma_bytes.len())
            .ok()
            .filter(|&len| len > 0)
            .ok_or_else(|| "src len bounds".to_owned())?;
        let dst_len = u32::try_from(expected_bytes.len())
            .ok()
            .filter(|&len| len > 0 && (len as usize) <= MAX_RNC_OUTPUT_BYTES)
            .ok_or_else(|| "dst len bounds".to_owned())?;

        let dst_va_end = dst_va
            .checked_add(dst_len)
            .ok_or_else(|| "dst_va_end overflow".to_owned())?;
        let dst_phys = direct_mapped_physical_span(dst_va, dst_va_end)
            .ok_or_else(|| "dst not direct mapped".to_owned())?;
        let dst_pa = dst_phys.start;
        let dst_end = dst_phys.end;
        let sentinel_pa = SENTINEL_RETURN_PC & 0x1fff_ffff;
        if dst_end > sentinel_pa || (dst_end as usize) > RDRAM_LEN {
            return Err("dst exceeds RDRAM".into());
        }

        // Determine the immutable resident code span strictly disjoint from
        // `[dst_pa, dst_end)`: either `dst` is completely disjoint from `boot`,
        // or `dst` shadows only a suffix of `boot` (`dst_pa > boot_phys_start`)
        // and the decoder must stay strictly within `[boot_va_start, dst_va)`.
        let (code_start, code_end, resident_va_end) =
            if dst_end <= self.boot_phys_start || dst_pa >= self.boot_phys_end {
                (self.boot_phys_start, self.boot_phys_end, self.boot_va_end)
            } else if dst_pa > self.boot_phys_start && dst_pa < self.boot_phys_end {
                (self.boot_phys_start, dst_pa, dst_va)
            } else {
                return Err("dst overlaps start of boot".into());
            };

        if !decoder_pc.is_multiple_of(4)
            || decoder_pc < self.boot_va_start
            || decoder_pc >= resident_va_end
        {
            return Err(format!("decoder_pc 0x{decoder_pc:08x} outside resident boot"));
        }

        // Place scratch compressed source and scratch stack cleanly outside
        // both `boot_phys` and `[dst_pa - guard, dst_end + guard)`.
        let src_alloc_len = src_len
            .checked_add(4)
            .and_then(align_up_page)
            .ok_or_else(|| "src_alloc_len overflow".to_owned())?;
        let needed_scratch = src_alloc_len
            .checked_add(PROBE_STACK_BYTES)
            .ok_or_else(|| "scratch size overflow".to_owned())?;
        let occ_boot = (
            align_down_page(self.boot_phys_start),
            align_up_page(self.boot_phys_end).ok_or_else(|| "boot page align overflow".to_owned())?,
        );
        let occ_dst_end = dst_end
            .checked_add(PROBE_GUARD_BYTES as u32)
            .and_then(align_up_page)
            .ok_or_else(|| "dst guard align overflow".to_owned())?;
        let occ_dst = (
            align_down_page(dst_pa.saturating_sub(PROBE_GUARD_BYTES as u32)),
            occ_dst_end,
        );
        let sentinel_page = align_down_page(sentinel_pa);
        let scratch_base =
            find_disjoint_scratch_region(&[occ_boot, occ_dst], sentinel_page, needed_scratch)
                .ok_or_else(|| "no disjoint scratch region in RDRAM".to_owned())?;
        let src_pa = scratch_base;
        let src_end = src_pa
            .checked_add(src_len)
            .and_then(|v| v.checked_add(4))
            .ok_or_else(|| "src_end overflow".to_owned())?;
        let stack_start = src_pa
            .checked_add(src_alloc_len)
            .ok_or_else(|| "stack_start overflow".to_owned())?;
        let stack_end = stack_start
            .checked_add(PROBE_STACK_BYTES)
            .ok_or_else(|| "stack_end overflow".to_owned())?;

        let bounds = ProbeBounds {
            code_start,
            code_end,
            src_start: src_pa,
            src_end,
            dst_start: dst_pa,
            dst_end,
            stack_start,
            stack_end,
            active: false,
            violation: false,
            dst_written: vec![0u8; (dst_len as usize).div_ceil(8)],
            dst_written_count: 0,
        };
        // Install the observer guard BEFORE any setup writes so setup writes
        // cannot leak to any previous observer.
        let Some(guard) = ProbeObserverGuard::install(bounds) else {
            return Err("observer install".into());
        };

        let before_guard_start = dst_pa.saturating_sub(PROBE_GUARD_BYTES as u32);
        let before_guard_len = dst_pa - before_guard_start;
        let after_guard_end = dst_end
            .saturating_add(PROBE_GUARD_BYTES as u32)
            .min(sentinel_pa);
        let after_guard_len = after_guard_end - dst_end;

        // Zero page-aligned scratch src and stack regions, then install DMA
        // bytes and pre-fill `[dst_pa, dst_end)` with `PROBE_GUARD_BYTE` via
        // XOR-3-safe byte stores while `guard` is installed (`active == false`).
        self.rdram_backing[src_pa as usize..stack_start as usize].fill(0);
        self.rdram_backing[stack_start as usize..stack_end as usize].fill(0);
        let (before_guard_expected, after_guard_expected) = {
            let mut setup_mem = Rdram::new(&mut self.rdram_backing);
            install_rdram_bytes(&mut setup_mem, src_pa, dma_bytes);
            install_rdram_fill(&mut setup_mem, dst_pa, dst_len, PROBE_GUARD_BYTE);
            (
                read_rdram_bytes(&setup_mem, before_guard_start, before_guard_len),
                read_rdram_bytes(&setup_mem, dst_end, after_guard_len),
            )
        };

        let mut context = RecompContext::new();
        let initial_sp = (RDRAM_KSEG0_START | (stack_end - 0x100)) as i32;
        context.set_r32(4, (RDRAM_KSEG0_START | src_pa) as i32);
        context.set_r32(5, dst_va as i32);
        context.set_r32(29, initial_sp);
        context.set_r32(31, SENTINEL_RETURN_PC as i32);
        context.set_thread_return_pc(Some(SENTINEL_RETURN_PC));
        for reg in 16u8..=23 {
            context.set_r32(reg, (0x1111_0000u32 + u32::from(reg)) as i32);
        }

        let max_insns = DECODER_BASE_INSNS
            .saturating_add(
                u64::from(src_len)
                    .saturating_add(u64::from(dst_len))
                    .saturating_mul(DECODER_INSNS_PER_BYTE),
            )
            .min(MAX_DECODER_STREAM_INSNS);

        guard.begin_execution();
        let exec_result: Result<(), String> = {
            let mut mem = Rdram::new(&mut self.rdram_backing);
            let mut pc = decoder_pc;
            let mut total_insns = 0u64;

            loop {
                if pc == SENTINEL_RETURN_PC {
                    break Ok(());
                }
                if !pc.is_multiple_of(4) || pc < self.boot_va_start || pc >= resident_va_end {
                    break Err(format!("decoder pc 0x{pc:08x} outside resident boot"));
                }
                let rel_off = (pc - self.boot_va_start) as usize;
                let Some(word_bytes) = self.boot_bytes.get(rel_off..rel_off + 4) else {
                    break Err(format!("decoder pc 0x{pc:08x} outside boot bytes"));
                };
                let primary_word = u32::from_be_bytes([
                    word_bytes[0],
                    word_bytes[1],
                    word_bytes[2],
                    word_bytes[3],
                ]);
                if decode(primary_word).has_delay_slot() {
                    let Some(delay_pc) = pc.checked_add(4) else {
                        break Err(format!("decoder delay slot overflow at 0x{pc:08x}"));
                    };
                    if delay_pc >= resident_va_end {
                        break Err(format!(
                            "decoder delay slot 0x{delay_pc:08x} outside resident boot"
                        ));
                    }
                }
                let Some(budget) = InstructionBudget::new(DECODER_PER_CALL_BUDGET) else {
                    break Err("budget".into());
                };
                let run = match self.catalog.activate_and_run(
                    ExecutionKey::new(BankId::new(0), GuestPc::new(pc)),
                    budget,
                    &mut context,
                    &mut mem,
                    |_| false,
                ) {
                    Ok(run) => run,
                    Err(e) => break Err(format!("decoder at 0x{pc:08x}: {e:?}")),
                };
                if run.instructions.iter().any(|inst| {
                    let pa = inst.physical_address;
                    pa < code_start || pa.checked_add(4).is_none_or(|end| end > code_end)
                }) {
                    break Err(format!(
                        "decoder fetched instruction outside resident boot at 0x{pc:08x}"
                    ));
                }
                total_insns = total_insns.saturating_add(u64::from(run.run.instructions));
                if total_insns > max_insns {
                    break Err(format!("decoder exceeded insn limit ({max_insns})"));
                }
                if guard.had_violation() {
                    break Err(format!("decoder bounds violation after 0x{pc:08x}"));
                }
                match run.run.exit {
                    BlockExit::Transfer(next)
                    | BlockExit::Checkpoint(next)
                    | BlockExit::Yield(next) => {
                        if run.run.instructions == 0 {
                            break Err(format!("decoder made zero progress at 0x{pc:08x}"));
                        }
                        pc = next.pc.get();
                    }
                    BlockExit::ResolveTransfer { target_pc, .. }
                    | BlockExit::ResolveCall { target_pc, .. } => {
                        if run.run.instructions == 0 {
                            break Err(format!("decoder made zero progress at 0x{pc:08x}"));
                        }
                        pc = target_pc.get();
                    }
                    BlockExit::ThreadReturn => {
                        break Ok(());
                    }
                    other => break Err(format!("decoder at 0x{pc:08x}: exit {other:?}")),
                }
            }
        };
        let (violation, dst_written_count) = guard.finish_execution();

        // Check outputs while `guard` is still installed (`active == false`),
        // then restore any overwritten shadowed `boot` tail before dropping
        // `guard` so neither verification reads nor tail restoration leak to
        // any prior observer.
        let verify_result = exec_result.and_then(|()| {
            if violation {
                return Err("decoder bounds violation".into());
            }
            if context.r(29) != i64::from(initial_sp) as u64 {
                return Err("decoder sp mismatch".into());
            }
            for reg in 16u8..=23 {
                let expected_reg = i64::from((0x1111_0000u32 + u32::from(reg)) as i32) as u64;
                if context.r(reg) != expected_reg {
                    return Err(format!("decoder callee-saved reg {reg} mismatch"));
                }
            }
            if dst_written_count != dst_len as usize {
                return Err(format!(
                    "decoder did not write every destination byte ({dst_written_count}/{dst_len})"
                ));
            }
            let mem = Rdram::new(&mut self.rdram_backing);
            let actual_out = read_rdram_bytes(&mem, dst_pa, dst_len);
            if actual_out != expected_bytes {
                return Err("decoder output mismatch against clean-room RNC-1 decode".into());
            }
            let before_guard = read_rdram_bytes(&mem, before_guard_start, before_guard_len);
            let after_guard = read_rdram_bytes(&mem, dst_end, after_guard_len);
            if before_guard != before_guard_expected || after_guard != after_guard_expected {
                return Err("decoder clobbered output guard band".into());
            }
            Ok(())
        });

        // Restore any shadowed suffix of `boot` overwritten during verification.
        if dst_pa < self.boot_phys_end && dst_end > self.boot_phys_start {
            let restore_start = dst_pa.max(self.boot_phys_start);
            let restore_end = dst_end.min(self.boot_phys_end);
            let rel_start = (restore_start - self.boot_phys_start) as usize;
            let rel_end = (restore_end - self.boot_phys_start) as usize;
            let mut restore_mem = Rdram::new(&mut self.rdram_backing);
            install_rdram_bytes(
                &mut restore_mem,
                restore_start,
                &self.boot_bytes[rel_start..rel_end],
            );
        }

        drop(guard);
        verify_result
    }
}

/// Derive the 4-byte-aligned `.text` end of a single-blob decoded overlay
/// `[start, start + bytes.len())`.
///
/// The decoded image packs `.text` before mutable `.data`. Scanning for the
/// highest `jr $ra` (`0x03e0_0008`) whose delay slot is architecturally valid
/// separates immutable code (digested & invalidated on write) from trailing
/// mutable `.data` (included in physical replacement invalidation without
/// retiring activation on data writes). Falls back to the full aligned image
/// when no `jr $ra` exists (e.g. compact synthetic leaf overlays).
pub(super) fn compute_single_blob_text_end(start: u32, decoded_bytes: &[u8]) -> Option<u32> {
    let aligned_len = align_down_4(u32::try_from(decoded_bytes.len()).ok()?);
    if aligned_len < 4 {
        return None;
    }
    let mut last_jr_ra_end: Option<u32> = None;
    let mut off = 0usize;
    while off + 8 <= aligned_len as usize {
        let word = u32::from_be_bytes([
            decoded_bytes[off],
            decoded_bytes[off + 1],
            decoded_bytes[off + 2],
            decoded_bytes[off + 3],
        ]);
        if word == 0x03e0_0008 {
            let delay = u32::from_be_bytes([
                decoded_bytes[off + 4],
                decoded_bytes[off + 5],
                decoded_bytes[off + 6],
                decoded_bytes[off + 7],
            ]);
            if !decode(delay).is_prohibited_in_delay_slot() {
                last_jr_ra_end = start.checked_add((off + 8) as u32);
            }
        }
        off += 4;
    }
    let full_aligned_end = start.checked_add(aligned_len)?;
    Some(last_jr_ra_end.unwrap_or(full_aligned_end).min(full_aligned_end))
}

/// Discover and admit selector-driven RNC method 1 compressed overlays loaded
/// from `boot`.
pub fn admit_boot_rnc1_evaluated_overlays_v1(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    boot: BootRomSpan,
    captures: &[BootCaptureBankV1],
    boot_executed_max_pa: Option<u32>,
) -> Result<BootRnc1AdmissionV1, String> {
    let Some(boot_len) = boot.va_end.checked_sub(boot.va_start) else {
        return Ok(BootRnc1AdmissionV1::empty());
    };
    if boot_len == 0
        || !boot.va_start.is_multiple_of(4)
        || !boot.va_end.is_multiple_of(4)
        || boot.va_start < RDRAM_KSEG0_START
        || boot.va_end > RDRAM_KSEG0_END
        || boot.rom_end.checked_sub(boot.rom_start) != Some(boot_len)
    {
        return Ok(BootRnc1AdmissionV1::empty());
    }
    let Some(boot_bytes) = rom.bytes.get(boot.rom_start as usize..boot.rom_end as usize) else {
        return Ok(BootRnc1AdmissionV1::empty());
    };
    let boot_proven = facts.proven_bank_images().into_iter().any(|b| {
        let BankBackingV1::RomAffine {
            rom_space: RomAddressSpace::Physical,
            rom_start,
            rom_end,
        } = b.backing
        else {
            return false;
        };
        b.bank == BOOT_BANK
            && b.va_start == boot.va_start
            && rom_start == boot.rom_start
            && rom_end >= boot.rom_end
    });
    if !boot_proven {
        return Ok(BootRnc1AdmissionV1::empty());
    }

    let boot_words: Vec<u32> = boot_bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect();

    let Ok(Some(pi_binding)) = discover_pi_start_dma_host_binding(&boot_words, boot.va_start)
    else {
        return Ok(BootRnc1AdmissionV1::empty());
    };
    let Ok(Some(recv_binding)) = discover_recv_mesg_host_binding(&boot_words, boot.va_start) else {
        return Ok(BootRnc1AdmissionV1::empty());
    };

    // Candidate loader functions are those enclosing a direct `osPiStartDma` call.
    let mut candidate_entries = BTreeSet::new();
    for (idx, &word) in boot_words.iter().enumerate() {
        let pc = boot.va_start + (idx as u32) * 4;
        if direct_jal_target(word, pc) == Some(pi_binding.vram) {
            if let Some(entry) = find_enclosing_prologue(&boot_words, boot.va_start, idx) {
                candidate_entries.insert(entry);
            }
        }
    }

    let mut matched_loaders = Vec::<(u32, Vec<SelectorArm>)>::new();
    for entry in candidate_entries {
        if let Some(arms) = analyze_rnc1_loader(
            &boot_words,
            boot.va_start,
            &rom.bytes,
            entry,
            pi_binding.vram,
            recv_binding.vram,
        ) {
            matched_loaders.push((entry, arms));
        }
    }

    if matched_loaders.is_empty() {
        return Ok(BootRnc1AdmissionV1::empty());
    }

    // Fail closed if any candidate stream fails clean-room RNC-1 validation,
    // diverges from bounded guest execution of `arm.decoder_pc` on the actual
    // ROM DMA bytes at `arm.dst_va`, or conflicts across distinct loaders.
    let mut evaluated_groups: Vec<Vec<(EvaluatedOverlayV1, u32, usize, usize)>> = Vec::new();
    for (_entry, arms) in matched_loaders {
        let mut stages = Vec::with_capacity(arms.len());
        let mut seen_banks = BTreeSet::new();
        let mut group_valid = true;
        for arm in arms {
            let Some(rom_end) = arm.rom_start.checked_add(arm.dma_len) else {
                group_valid = false;
                break;
            };
            if rom.bytes.get(arm.rom_start as usize..rom_end as usize).is_none() {
                group_valid = false;
                break;
            }
            let source = MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: arm.rom_start,
                rom_end,
                cursor: 0,
            };
            let limits = MaterializedImageLimitsV1 {
                max_source_bytes: arm.dma_len as usize,
                max_stream_output_bytes: MAX_RNC_OUTPUT_BYTES,
                max_aggregate_output_bytes: MAX_RNC_OUTPUT_BYTES,
                max_streams: 1,
                ..Default::default()
            };
            let Ok(image) = evaluate_materialized_image_v1(
                rom,
                facts,
                &source,
                &MaterializationEvaluatorV1::RncMethod1V1,
                limits,
            ) else {
                group_valid = false;
                break;
            };
            let output_len = image.receipt().output_len;
            let Some(decoded_end) = arm.dst_va.checked_add(output_len) else {
                group_valid = false;
                break;
            };
            let Some(bss_end) = align_up_4(decoded_end) else {
                group_valid = false;
                break;
            };
            if bss_end > RDRAM_KSEG0_END {
                group_valid = false;
                break;
            }
            let Some(text_end) = compute_single_blob_text_end(arm.dst_va, image.bytes()) else {
                group_valid = false;
                break;
            };
            if !(arm.dst_va < text_end && text_end <= bss_end) {
                group_valid = false;
                break;
            }
            let bank = format!("evaluated_rnc1_{:08x}", arm.rom_start);
            if !seen_banks.insert(bank.clone()) {
                // Two distinct selectors mapped to the exact same ROM source.
                group_valid = false;
                break;
            }
            stages.push((
                EvaluatedOverlayV1 {
                    bank,
                    caller: BOOT_BANK.to_owned(),
                    caller_digest: String::new(),
                    start: arm.dst_va,
                    text_end,
                    bss_end,
                    image,
                },
                arm.decoder_pc,
                arm.rom_start as usize,
                rom_end as usize,
            ));
        }
        if !group_valid || stages.is_empty() {
            return Ok(BootRnc1AdmissionV1::empty());
        }
        // Reject equal or prefix-compatible text in the same slot (live SHA-256
        // activation must uniquely identify the loaded generation).
        for i in 0..stages.len() {
            let ti = stages[i].0.input().bytes;
            for stage_j in &stages[..i] {
                let tj = stage_j.0.input().bytes;
                if stage_j.0.start == stages[i].0.start
                    && (ti.starts_with(tj) || tj.starts_with(ti))
                {
                    return Ok(BootRnc1AdmissionV1::empty());
                }
            }
        }
        evaluated_groups.push(stages);
    }

    // Verify every candidate DMA stream under isolated bounded guest execution
    // at its actual destination address before admitting any group.
    let stream_checks: Vec<GuestRnc1StreamCheck<'_>> = evaluated_groups
        .iter()
        .flatten()
        .map(|(stage, decoder_pc, rom_start, rom_end)| GuestRnc1StreamCheck {
            decoder_pc: *decoder_pc,
            dst_va: stage.start,
            dma_bytes: &rom.bytes[*rom_start..*rom_end],
            expected_bytes: stage.image.bytes(),
        })
        .collect();
    if verify_guest_rnc1_streams_isolated(boot.va_start, boot_bytes, &stream_checks).is_err() {
        return Ok(BootRnc1AdmissionV1::empty());
    }

    let evaluated_groups: Vec<Vec<EvaluatedOverlayV1>> = evaluated_groups
        .into_iter()
        .map(|group| group.into_iter().map(|(stage, _, _, _)| stage).collect())
        .collect();

    // Reject conflicting writers across distinct loaders targeting overlapping
    // physical spans.
    let mut group_spans: Vec<(u32, u32)> = Vec::with_capacity(evaluated_groups.len());
    for group in &evaluated_groups {
        let Some(min_s) = group.iter().map(|s| s.start).min() else {
            return Ok(BootRnc1AdmissionV1::empty());
        };
        let Some(max_e) = group.iter().map(|s| s.bss_end).max() else {
            return Ok(BootRnc1AdmissionV1::empty());
        };
        let Some(phys) = direct_mapped_physical_span(min_s, max_e) else {
            return Ok(BootRnc1AdmissionV1::empty());
        };
        if group_spans
            .iter()
            .any(|&(a, b)| phys.start < b && a < phys.end)
        {
            return Ok(BootRnc1AdmissionV1::empty());
        }
        group_spans.push((phys.start, phys.end));
    }

    let mut all_stages: Vec<EvaluatedOverlayV1> =
        evaluated_groups.into_iter().flatten().collect();

    // Refuse any physical overlap with captured boot banks.
    for stage in &all_stages {
        let Some(stage_phys) = direct_mapped_physical_span(stage.start, stage.bss_end) else {
            return Ok(BootRnc1AdmissionV1::empty());
        };
        for cap in captures {
            let Some(cap_len) = cap.va_end.checked_sub(cap.va_start) else {
                return Ok(BootRnc1AdmissionV1::empty());
            };
            let Some(cap_end) = cap.physical_start.checked_add(cap_len) else {
                return Ok(BootRnc1AdmissionV1::empty());
            };
            if stage_phys.start < cap_end && cap.physical_start < stage_phys.end {
                return Ok(BootRnc1AdmissionV1::empty());
            }
        }
    }

    // Handle shadowed-boot overlap cleanly via `validate_static_boot_tail_trim`.
    let min_stage_start = all_stages.iter().map(|s| s.start).min();
    let boot_trim_va_end = match min_stage_start {
        Some(split) if boot.va_start < split && split < boot.va_end => {
            let mut overlay_slices: Vec<OverlaySlice<'_>> = all_stages
                .iter()
                .map(|stage| OverlaySlice {
                    va_start: stage.start,
                    bytes: stage.input().bytes,
                })
                .collect();
            overlay_slices.extend(captures.iter().map(|bank| OverlaySlice {
                va_start: bank.va_start,
                bytes: bank.bytes.as_slice(),
            }));
            if validate_static_boot_tail_trim(
                rom,
                facts,
                boot,
                split,
                &overlay_slices,
                boot_executed_max_pa,
            )
            .is_err()
            {
                return Ok(BootRnc1AdmissionV1::empty());
            }
            Some(split)
        }
        Some(split) if split <= boot.va_start => {
            // Cannot overwrite the start of `boot`.
            return Ok(BootRnc1AdmissionV1::empty());
        }
        _ => None,
    };

    // Bind `caller_digest` to the exact resident `boot` bytes after any validated trim.
    let effective_boot_end = boot_trim_va_end.unwrap_or(boot.va_end);
    let effective_boot_len = (effective_boot_end - boot.va_start) as usize;
    let caller_digest = format!("{:x}", Sha256::digest(&boot_bytes[..effective_boot_len]));
    for stage in &mut all_stages {
        stage.caller_digest = caller_digest.clone();
    }

    for stage in &all_stages {
        let fact = facts.insert(Fact::EvaluatedImage {
            bank: stage.bank.clone(),
            va_start: stage.start,
            va_end: stage.start + stage.image.receipt().output_len,
            receipt: stage.image.receipt().clone(),
        });
        facts
            .conclude(
                format!("bank:{}", stage.bank),
                ProofState::Proven,
                vec![fact],
                "selector_rnc1_loader_v1",
            )
            .map_err(|e| e.to_string())?;
    }

    Ok(BootRnc1AdmissionV1 {
        stages: all_stages,
        boot_trim_va_end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        banks::BOOT_BANK,
        dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput},
        facts::{
            function_entry_subject, BankAddr, CandidateDetector, FunctionEntryEvidence,
            RomAddressSpace,
        },
        generation_topology::{
            build_generation_topology_with_evaluated_overlays_v1,
            validate_catalog_bound_exact_transfer_context_with_boot_captures_v1,
            CatalogBoundExactTransferResolutionV1, ExactTransferKindV1, ExactTransferRequestV1,
        },
        rnc1::{encode_rnc1_stream, materialize_rnc1_stream, Rnc1ChunkSpec, Rnc1Limits},
        runtime_generation_catalog::build_backed_dense_generation_catalog_with_boot_captures_v1,
        snapshot::compose_materialized_banks_catalog_bound_v1,
    };

    const BOOT_VA: u32 = 0x8000_0400;
    const BOOT_ROM: u32 = 0x1000;

    fn i_op(op: u32, rs: u32, rt: u32, imm: i16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
    }

    fn j_op(op: u32, target: u32) -> u32 {
        (op << 26) | ((target & 0x0fff_ffff) >> 2)
    }

    #[test]
    fn single_blob_text_end_excludes_trailing_data_and_preserves_code() {
        let mut decoded = vec![0u8; 32];
        // Words 0..2: valid function ending with jr $ra; nop
        decoded[0..4].copy_from_slice(&i_op(9, 0, 2, 1).to_be_bytes()); // addiu v0, zero, 1
        decoded[4..8].copy_from_slice(&0x03e0_0008u32.to_be_bytes()); // jr ra
        decoded[8..12].copy_from_slice(&0u32.to_be_bytes()); // nop
        // Words 3..7: non-code trailing data (and odd trailing bytes)
        decoded[12..32].fill(0x7f);
        decoded.extend_from_slice(&[0xaa, 0xbb]); // non-4-byte-aligned total length

        let start = 0x800d_0000;
        let text_end = compute_single_blob_text_end(start, &decoded).unwrap();
        assert_eq!(text_end, start + 12);
    }

    #[test]
    fn shadowed_boot_overlap_trims_stale_tail_and_rederives_cfg_without_bogus_boundary_root() {
        // Synthetic ROM with boot [0x8000_0400, 0x8000_2400):
        // - boot prefix [0x8000_0400, 0x8000_1400) calls 0x8000_1800 (inside
        //   boot's stale zero-padded tail [0x8000_1400, 0x8000_2400)).
        // - Cold boot bytes at 0x8000_1800..0x8000_2400 are all zeros (would
        //   walk nops and RanOffEndFallthrough at 0x8000_2400!).
        // - Two RNC-1 overlay streams decode to [0x8000_1400, 0x8000_2600):
        //   selector 1 has a multi-block function at 0x8000_1800 that spans
        //   across the former cold boot boundary 0x8000_2400 as interior code!
        const OVERLAY_VA: u32 = 0x8000_1400;
        const BOOT_END: u32 = 0x8000_2400;
        const SHADOW_ENTRY: u32 = 0x8000_1800;

        // Build selector-1 decoded image: [0x8000_1400, 0x8000_2600)
        // Put a clean function at SHADOW_ENTRY (offset 0x400) that jumps to
        // 0x8000_23f8, executes across 0x8000_2400 (interior code!), and returns.
        let mut sel1_plain = vec![0u8; 0x1200];
        let write_w = |buf: &mut [u8], va: u32, w: u32| {
            let off = (va - OVERLAY_VA) as usize;
            buf[off..off + 4].copy_from_slice(&w.to_be_bytes());
        };
        // Entry at 0x8000_1800 jumps to 0x8000_23f8 (right before old boot end).
        write_w(&mut sel1_plain, SHADOW_ENTRY, j_op(2, 0x8000_23f8));
        write_w(&mut sel1_plain, SHADOW_ENTRY + 4, 0);
        // Interior instructions crossing 0x8000_2400 seamlessly:
        write_w(&mut sel1_plain, 0x8000_23f8, i_op(9, 0, 2, 42)); // addiu v0, zero, 42
        write_w(&mut sel1_plain, 0x8000_23fc, i_op(9, 2, 2, 1)); // addiu v0, v0, 1
        write_w(&mut sel1_plain, 0x8000_2400, i_op(9, 2, 2, 2)); // interior code at old boot end!
        write_w(&mut sel1_plain, 0x8000_2404, 0x03e0_0008); // jr ra
        write_w(&mut sel1_plain, 0x8000_2408, 0); // nop
        // Trailing mutable data after text_end (0x8000_240c..0x8000_2600):
        sel1_plain[0x100c..0x1200].fill(0x55);

        let sel1_rnc = encode_rnc1_stream(&[Rnc1ChunkSpec {
            subchunks: vec![(&sel1_plain, None)],
        }]);
        let mut sel0_plain = vec![0u8; 0x1100];
        write_w(&mut sel0_plain, SHADOW_ENTRY, i_op(9, 0, 2, 7));
        write_w(&mut sel0_plain, SHADOW_ENTRY + 4, 0x03e0_0008);
        write_w(&mut sel0_plain, SHADOW_ENTRY + 8, 0);
        let sel0_rnc = encode_rnc1_stream(&[Rnc1ChunkSpec {
            subchunks: vec![(&sel0_plain, None)],
        }]);

        let mut raw = vec![0u8; 0x10000];
        raw[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        raw[8..12].copy_from_slice(&BOOT_VA.to_be_bytes());
        // Boot entry at 0x8000_0400: call SHADOW_ENTRY, then return.
        let put_boot = |buf: &mut [u8], va: u32, w: u32| {
            let off = BOOT_ROM as usize + (va - BOOT_VA) as usize;
            buf[off..off + 4].copy_from_slice(&w.to_be_bytes());
        };
        put_boot(&mut raw, BOOT_VA, i_op(9, 29, 29, -24));
        put_boot(&mut raw, BOOT_VA + 4, i_op(43, 29, 31, 20));
        put_boot(&mut raw, BOOT_VA + 8, j_op(3, SHADOW_ENTRY));
        put_boot(&mut raw, BOOT_VA + 12, 0);
        put_boot(&mut raw, BOOT_VA + 16, i_op(35, 29, 31, 20));
        put_boot(&mut raw, BOOT_VA + 20, 0x03e0_0008);
        put_boot(&mut raw, BOOT_VA + 24, i_op(9, 29, 29, 24));

        // Place RNC-1 streams in cartridge ROM with trailing DMA padding.
        let rom0 = 0x5000usize;
        let rom1 = 0x8000usize;
        raw[rom0..rom0 + sel0_rnc.len()].copy_from_slice(&sel0_rnc);
        raw[rom0 + sel0_rnc.len()..rom0 + sel0_rnc.len() + 32].fill(0xcc);
        raw[rom1..rom1 + sel1_rnc.len()].copy_from_slice(&sel1_rnc);
        raw[rom1 + sel1_rnc.len()..rom1 + sel1_rnc.len() + 32].fill(0xdd);

        let rom = crate::normalize(&raw).unwrap();
        let mut facts = FactDb::new();
        let map = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: BOOT_ROM,
            rom_end: BOOT_ROM + (BOOT_END - BOOT_VA),
            va_start: BOOT_VA,
            va_end: BOOT_END,
        });
        facts
            .conclude(format!("bank:{BOOT_BANK}"), ProofState::Proven, vec![map], "test")
            .unwrap();
        let entry_fact = facts.insert(Fact::FunctionEntryClaim {
            target: BankAddr::new(BOOT_BANK, BOOT_VA),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                function_entry_subject(&BankAddr::new(BOOT_BANK, BOOT_VA)),
                ProofState::Proven,
                vec![entry_fact],
                "test",
            )
            .unwrap();

        // Evaluate both streams via RncMethod1V1.
        let eval_stage = |rom_start: u32, len: usize, facts: &mut FactDb| {
            let source = MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start,
                rom_end: rom_start + len as u32 + 32,
                cursor: 0,
            };
            let image = evaluate_materialized_image_v1(
                &rom,
                facts,
                &source,
                &MaterializationEvaluatorV1::RncMethod1V1,
                MaterializedImageLimitsV1::default(),
            )
            .unwrap();
            let text_end = compute_single_blob_text_end(OVERLAY_VA, image.bytes()).unwrap();
            let bss_end = align_up_4(OVERLAY_VA + image.receipt().output_len).unwrap();
            let bank = format!("evaluated_rnc1_{rom_start:08x}");
            let fact = facts.insert(Fact::EvaluatedImage {
                bank: bank.clone(),
                va_start: OVERLAY_VA,
                va_end: OVERLAY_VA + image.receipt().output_len,
                receipt: image.receipt().clone(),
            });
            facts
                .conclude(format!("bank:{bank}"), ProofState::Proven, vec![fact], "test")
                .unwrap();
            EvaluatedOverlayV1 {
                bank,
                caller: BOOT_BANK.to_owned(),
                caller_digest: String::new(),
                start: OVERLAY_VA,
                text_end,
                bss_end,
                image,
            }
        };
        let mut stages = vec![
            eval_stage(rom0 as u32, sel0_rnc.len(), &mut facts),
            eval_stage(rom1 as u32, sel1_rnc.len(), &mut facts),
        ];

        // Validate shadowed-boot trim at OVERLAY_VA.
        let boot_span = BootRomSpan {
            rom_start: BOOT_ROM,
            rom_end: BOOT_ROM + (BOOT_END - BOOT_VA),
            va_start: BOOT_VA,
            va_end: BOOT_END,
        };
        let slices: Vec<_> = stages
            .iter()
            .map(|s| OverlaySlice {
                va_start: s.start,
                bytes: s.input().bytes,
            })
            .collect();
        validate_static_boot_tail_trim(&rom, &facts, boot_span, OVERLAY_VA, &slices, None)
            .expect("shadowed stale zero tail must trim cleanly");

        let trimmed_boot_len = OVERLAY_VA - BOOT_VA;
        let trimmed_boot = &rom.bytes[BOOT_ROM as usize..BOOT_ROM as usize + trimmed_boot_len as usize];
        let digest = format!("{:x}", Sha256::digest(trimmed_boot));
        for stage in &mut stages {
            stage.caller_digest = digest.clone();
        }

        let pack = build_dense_aot_pack_v1(
            &rom,
            &[DenseAotGenerationInput {
                name: BOOT_BANK,
                source_rom_start: BOOT_ROM,
                source_rom_end: BOOT_ROM + trimmed_boot_len,
                load_start: BOOT_VA,
                text_start: BOOT_VA,
                text_end: OVERLAY_VA,
                data_start: OVERLAY_VA,
                data_end: OVERLAY_VA,
                bss_start: OVERLAY_VA,
                bss_end: OVERLAY_VA,
            }],
        )
        .unwrap();
        let topology = build_generation_topology_with_evaluated_overlays_v1(
            &rom, &pack, BOOT_BANK, b"test", &[], &[], &stages,
        )
        .unwrap();
        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom, &pack, &topology, &[],
        )
        .unwrap();
        let context = validate_catalog_bound_exact_transfer_context_with_boot_captures_v1(
            &rom, &pack, &topology, &catalog, &[],
        )
        .unwrap();
        let res = context
            .verify(ExactTransferRequestV1 {
                source_bank: BOOT_BANK.to_owned(),
                source_pc: BOOT_VA + 8,
                kind: ExactTransferKindV1::Call,
                target_pc: SHADOW_ENTRY,
            })
            .unwrap();
        let CatalogBoundExactTransferResolutionV1::Guarded(set) = res else {
            panic!("expected Guarded resolution for boot->evaluated_overlay call, got {res:?}");
        };
        assert_eq!(set.0.len(), 2);

        // Compose and verify: 0x8000_2400 is interior code in sel1, NEVER seeded
        // as a bogus function root!
        let mut inputs = vec![crate::snapshot::MaterializedBankInput {
            bank: BOOT_BANK,
            va_start: BOOT_VA,
            bytes: trimmed_boot,
            seed_roots: &[BOOT_VA],
        }];
        inputs.extend(stages.iter().map(|s| s.input()));
        let composed = compose_materialized_banks_catalog_bound_v1(
            &rom,
            &facts,
            &inputs,
            &pack,
            &topology,
            catalog.canonical_definition_sha256(),
            &set.0,
        )
        .unwrap();
        let sel1_bank = composed
            .snapshots()
            .iter()
            .flat_map(|s| &s.banks)
            .find(|b| b.input.bank == stages[1].bank)
            .unwrap();
        assert!(sel1_bank
            .authority_closure
            .cfg
            .proven_roots
            .contains(&SHADOW_ENTRY));
        assert!(
            !sel1_bank
                .authority_closure
                .cfg
                .proven_roots
                .contains(&BOOT_END),
            "former cold boot boundary 0x8000_2400 must be interior code, not a bogus root"
        );
        assert!(
            sel1_bank
                .authority_closure
                .cfg
                .blocks
                .iter()
                .any(|b| b.start_va <= BOOT_END && BOOT_END < b.end_va),
            "0x8000_2400 must be covered as interior code inside a block"
        );

        // Verify .data write preserves activation while .text write retires it.
        let pa = OVERLAY_VA & 0x1fff_ffff;
        let sel1_bytes = stages[1].image.bytes();
        let got = catalog
            .activate_for_fetch_with_physical(GuestPc::new(SHADOW_ENTRY), |p| {
                sel1_bytes[(p - pa) as usize]
            })
            .unwrap();
        assert!(catalog.resolve_active(GuestPc::new(SHADOW_ENTRY)).is_ok());
        // Write in trailing .data (after text_end = 0x8000_240c) keeps it active:
        let data_pa = (stages[1].text_end & 0x1fff_ffff) + 4;
        assert!(catalog
            .invalidate_physical_write(data_pa, data_pa + 4)
            .unwrap()
            .is_empty());
        assert!(catalog.resolve_active(GuestPc::new(SHADOW_ENTRY)).is_ok());
        // Write in .text retires it:
        let text_pa = SHADOW_ENTRY & 0x1fff_ffff;
        assert_eq!(
            catalog
                .invalidate_physical_write(text_pa, text_pa + 4)
                .unwrap(),
            [got.generation]
        );
        assert!(catalog.resolve_active(GuestPc::new(SHADOW_ENTRY)).is_err());
    }

    #[test]
    fn rnc1_loader_symbolic_recognizer_admits_valid_loader_and_rejects_mutations() {
        const PI_VA: u32 = 0x8000_0900;
        const RECV_VA: u32 = 0x8000_0940;
        const ALLOC_VA: u32 = 0x8000_0980;
        const DEC_VA: u32 = 0x8000_09c0;
        const LOADER_VA: u32 = 0x8000_0500;
        const CALLER_VA: u32 = 0x8000_0440;
        const DST_VA: u32 = 0x800d_0000;
        const MQ_VA: u32 = 0x8006_1000;
        const ROM0: u32 = 0x4000;
        const ROM1: u32 = 0x5000;
        const DMA0: u32 = 0x0100;
        const DMA1: u32 = 0x0140;

        let mut rom = vec![0u8; 0x8000];
        rom[ROM0 as usize..ROM0 as usize + 4].copy_from_slice(b"RNC\x01");
        rom[ROM1 as usize..ROM1 as usize + 4].copy_from_slice(b"RNC\x01");

        let mut words = vec![0u32; 0x200]; // [0x8000_0400 .. 0x8000_0c00)
        let put = |words: &mut [u32], va: u32, w: u32| {
            words[((va - BOOT_VA) / 4) as usize] = w;
        };

        // Callers passing selector 0 and selector 1 in delay slots.
        put(&mut words, CALLER_VA, j_op(3, LOADER_VA));
        put(&mut words, CALLER_VA + 4, i_op(9, 0, 4, 0)); // a0 = 0
        put(&mut words, CALLER_VA + 8, j_op(3, LOADER_VA));
        put(&mut words, CALLER_VA + 12, i_op(9, 0, 4, 1)); // a0 = 1

        // Stub targets inside boot.
        for stub in [PI_VA, RECV_VA, ALLOC_VA, DEC_VA] {
            put(&mut words, stub, 0x03e0_0008);
            put(&mut words, stub + 4, 0);
        }

        // Two-choice loader at LOADER_VA:
        let mut pc = LOADER_VA;
        let emit = |words: &mut [u32], pc: &mut u32, w: u32| -> u32 {
            let cur = *pc;
            put(words, cur, w);
            *pc += 4;
            cur
        };
        emit(&mut words, &mut pc, i_op(9, 29, 29, -56)); // addiu sp, sp, -56
        emit(&mut words, &mut pc, i_op(43, 29, 31, 48)); // sw ra, 48(sp)
        emit(&mut words, &mut pc, i_op(12, 4, 4, 0xff)); // andi a0, a0, 0xff
        let beq0_pc = emit(&mut words, &mut pc, i_op(4, 4, 0, 4)); // beq a0, zero, arm0
        emit(&mut words, &mut pc, 0); // nop
        emit(&mut words, &mut pc, i_op(9, 0, 2, 1)); // addiu v0, zero, 1
        let beq1_pc = emit(&mut words, &mut pc, i_op(4, 4, 2, 6)); // beq a0, v0, arm1
        emit(&mut words, &mut pc, 0); // nop
        let default_j_pc = emit(&mut words, &mut pc, 0); // placeholder j merge
        emit(&mut words, &mut pc, 0); // nop
        // arm0:
        let arm0_pc = pc;
        put(
            &mut words,
            beq0_pc,
            i_op(4, 4, 0, ((arm0_pc - (beq0_pc + 4)) / 4) as i16),
        );
        emit(&mut words, &mut pc, i_op(15, 0, 19, 0xb000u16 as i16)); // lui s3, 0xb000
        emit(&mut words, &mut pc, i_op(9, 19, 19, ROM0 as i16)); // addiu s3, s3, ROM0
        emit(&mut words, &mut pc, i_op(9, 0, 18, DMA0 as i16)); // addiu s2, zero, DMA0
        let arm0_j_pc = emit(&mut words, &mut pc, 0); // placeholder j merge
        emit(&mut words, &mut pc, 0);
        // arm1:
        let arm1_pc = pc;
        put(
            &mut words,
            beq1_pc,
            i_op(4, 4, 2, ((arm1_pc - (beq1_pc + 4)) / 4) as i16),
        );
        emit(&mut words, &mut pc, i_op(15, 0, 19, 0xb000u16 as i16)); // lui s3, 0xb000
        emit(&mut words, &mut pc, i_op(9, 19, 19, ROM1 as i16)); // addiu s3, s3, ROM1
        emit(&mut words, &mut pc, i_op(9, 0, 18, DMA1 as i16)); // addiu s2, zero, DMA1
        // merge:
        let merge_pc = pc;
        put(&mut words, default_j_pc, j_op(2, merge_pc));
        put(&mut words, arm0_j_pc, j_op(2, merge_pc));
        emit(&mut words, &mut pc, j_op(3, ALLOC_VA)); // jal malloc(s2)
        emit(&mut words, &mut pc, (18 << 21) | (4 << 11) | 0x21); // addu a0, s2, zero
        emit(&mut words, &mut pc, (2 << 21) | (17 << 11) | 0x21); // addu s1, v0, zero
        // osPiStartDma(..., dir=0, devAddr=s3, vAddr=s1, nbytes=s2, mq=MQ_VA)
        let dir_pc = emit(&mut words, &mut pc, i_op(9, 0, 6, 0)); // a2 = OS_READ (0)
        emit(&mut words, &mut pc, (19 << 21) | (7 << 11) | 0x21); // addu a3, s3, zero
        emit(&mut words, &mut pc, i_op(15, 0, 16, (MQ_VA >> 16) as i16)); // lui s0
        emit(&mut words, &mut pc, i_op(9, 16, 16, (MQ_VA & 0xffff) as i16)); // addiu s0
        emit(&mut words, &mut pc, i_op(43, 29, 17, 16)); // sw s1, 16(sp)
        emit(&mut words, &mut pc, i_op(43, 29, 18, 20)); // sw s2, 20(sp)
        emit(&mut words, &mut pc, j_op(3, PI_VA)); // jal osPiStartDma
        emit(&mut words, &mut pc, i_op(43, 29, 16, 24)); // sw s0, 24(sp)
        // osRecvMesg(mq=s0, msg, block=1)
        let mq_pass_pc = emit(&mut words, &mut pc, (16 << 21) | (4 << 11) | 0x21); // addu a0, s0, zero
        emit(&mut words, &mut pc, j_op(3, RECV_VA)); // jal osRecvMesg
        let block_flag_pc = emit(&mut words, &mut pc, i_op(9, 0, 6, 1)); // a2 = OS_MESG_BLOCK (1)
        // "RNC" header check
        emit(&mut words, &mut pc, i_op(36, 17, 3, 0)); // lbu v1, 0(s1)
        emit(&mut words, &mut pc, i_op(9, 0, 2, b'R' as i16));
        let bne_r_pc = emit(&mut words, &mut pc, 0); // placeholder bne v1, v0, done
        emit(&mut words, &mut pc, i_op(9, 0, 2, b'N' as i16));
        emit(&mut words, &mut pc, i_op(36, 17, 3, 1)); // lbu v1, 1(s1)
        let bne_n_pc = emit(&mut words, &mut pc, 0); // placeholder bne v1, v0, done
        emit(&mut words, &mut pc, i_op(9, 0, 2, b'C' as i16));
        emit(&mut words, &mut pc, i_op(36, 17, 3, 2)); // lbu v1, 2(s1)
        let bne_c_pc = emit(&mut words, &mut pc, 0); // placeholder bne v1, v0, done
        emit(&mut words, &mut pc, 0); // nop
        // Decode call: decoder(s1, DST_VA)
        emit(&mut words, &mut pc, i_op(15, 0, 5, (DST_VA >> 16) as i16));
        emit(&mut words, &mut pc, i_op(9, 5, 5, (DST_VA & 0xffff) as i16));
        emit(&mut words, &mut pc, j_op(3, DEC_VA));
        emit(&mut words, &mut pc, (17 << 21) | (4 << 11) | 0x21); // addu a0, s1, zero
        let post_decode_slot_pc = emit(&mut words, &mut pc, 0); // nop (mutated to store in negative test)
        // done:
        let done_pc = pc;
        for bne_pc in [bne_r_pc, bne_n_pc, bne_c_pc] {
            put(
                &mut words,
                bne_pc,
                i_op(5, 3, 2, ((done_pc - (bne_pc + 4)) / 4) as i16),
            );
        }
        emit(&mut words, &mut pc, i_op(35, 29, 31, 48)); // lw ra, 48(sp)
        emit(&mut words, &mut pc, 0x03e0_0008); // jr ra
        emit(&mut words, &mut pc, i_op(9, 29, 29, 56)); // addiu sp, sp, 56

        // Positive case: both selector 0 and selector 1 admitted cleanly.
        let arms = analyze_rnc1_loader(&words, BOOT_VA, &rom, LOADER_VA, PI_VA, RECV_VA)
            .expect("valid two-choice RNC-1 loader must be recognized");
        assert_eq!(arms.len(), 2);
        assert_eq!(arms[0].selector, 0);
        assert_eq!(arms[0].rom_start, ROM0);
        assert_eq!(arms[0].dma_len, DMA0);
        assert_eq!(arms[0].decoder_pc, DEC_VA);
        assert_eq!(arms[0].dst_va, DST_VA);
        assert_eq!(arms[1].selector, 1);
        assert_eq!(arms[1].rom_start, ROM1);
        assert_eq!(arms[1].dma_len, DMA1);

        // Negative 1: non-blocking osRecvMesg (flag = 0) -> rejected.
        let mut bad = words.clone();
        put(&mut bad, block_flag_pc, i_op(9, 0, 6, 0));
        assert!(analyze_rnc1_loader(&bad, BOOT_VA, &rom, LOADER_VA, PI_VA, RECV_VA).is_none());

        // Negative 2: mismatched message queue -> rejected.
        let mut bad = words.clone();
        put(&mut bad, mq_pass_pc, i_op(9, 16, 4, 4));
        assert!(analyze_rnc1_loader(&bad, BOOT_VA, &rom, LOADER_VA, PI_VA, RECV_VA).is_none());

        // Negative 3: OS_WRITE direction (1) -> rejected.
        let mut bad = words.clone();
        put(&mut bad, dir_pc, i_op(9, 0, 6, 1));
        assert!(analyze_rnc1_loader(&bad, BOOT_VA, &rom, LOADER_VA, PI_VA, RECV_VA).is_none());

        // Negative 4: bypassed "RNC" header check (bne -> nop) -> rejected.
        let mut bad = words.clone();
        put(&mut bad, bne_r_pc, 0);
        assert!(analyze_rnc1_loader(&bad, BOOT_VA, &rom, LOADER_VA, PI_VA, RECV_VA).is_none());

        // Negative 5: caller passing unproved selector 2 -> rejected.
        let mut bad = words.clone();
        put(&mut bad, CALLER_VA + 16, j_op(3, LOADER_VA));
        put(&mut bad, CALLER_VA + 20, i_op(9, 0, 4, 2));
        assert!(analyze_rnc1_loader(&bad, BOOT_VA, &rom, LOADER_VA, PI_VA, RECV_VA).is_none());

        // Negative 6: post-decode write into output region -> rejected.
        let mut bad = words.clone();
        put(&mut bad, post_decode_slot_pc, i_op(43, 5, 0, 0)); // sw zero, 0(a1)
        assert!(analyze_rnc1_loader(&bad, BOOT_VA, &rom, LOADER_VA, PI_VA, RECV_VA).is_none());
    }

    fn r_op(rs: u32, rt: u32, rd: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | funct
    }

    fn shift_op(rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        (rt << 16) | (rd << 11) | (sa << 6) | funct
    }

    #[test]
    fn selector_slicer_invalidates_clobbered_temp_gprs_and_rejects_bypassing_branches() {
        const LOADER_VA: u32 = 0x8000_0600;
        let run_slice = |code: &[u32], call_idx: usize| -> Option<u32> {
            let targets = collect_control_targets(code, BOOT_VA);
            slice_caller_selector_a0(code, BOOT_VA, call_idx, &targets)
        };

        // 1. Clobbering `$t0` via `xor t0, a1, a2` before `jal loader; or a0, t0, zero`
        //    MUST invalidate `$t0` instead of leaking the stale `li t0, 0`.
        let xor_clobber = [
            i_op(9, 0, 8, 0),            // addiu t0, zero, 0
            r_op(5, 6, 8, 0x26),         // xor   t0, a1, a2
            j_op(3, LOADER_VA),          // jal   loader
            r_op(8, 0, 4, 0x25),         // or    a0, t0, zero
        ];
        assert_eq!(run_slice(&xor_clobber, 2), None);

        // 2. Unrecognized instruction between `li t0, 0` and `or a0, t0, zero`
        //    MUST conservatively clear all non-zero GPRs.
        let unknown_clobber = [
            i_op(9, 0, 8, 0),            // addiu t0, zero, 0
            0x7000_0000,                 // Unknown opcode (SPECIAL2 on non-R4300i)
            j_op(3, LOADER_VA),          // jal   loader
            r_op(8, 0, 4, 0x25),         // or    a0, t0, zero
        ];
        assert_eq!(run_slice(&unknown_clobber, 2), None);

        // 3. Branch targeting `jal loader` directly bypasses preceding `li a0, 0`
        //    and MUST be rejected.
        let bypass_call = [
            i_op(4, 16, 0, 2),           // 0x8000_0400: beq s0, zero, +2 -> 0x8000_040c (jal)
            0,                           // 0x8000_0404: nop
            i_op(9, 0, 4, 0),            // 0x8000_0408: addiu a0, zero, 0 (bypassed!)
            j_op(3, LOADER_VA),          // 0x8000_040c: jal loader
            0,                           // 0x8000_0410: nop
        ];
        assert_eq!(run_slice(&bypass_call, 3), None);

        // 4. Branch targeting an instruction strictly between `li a0, 0` and
        //    `jal loader` also bypasses the definition and MUST be rejected.
        let bypass_mid = [
            i_op(4, 16, 0, 2),           // 0x8000_0400: beq s0, zero, +2 -> 0x8000_040c (mid nop)
            0,                           // 0x8000_0404: nop
            i_op(9, 0, 4, 0),            // 0x8000_0408: addiu a0, zero, 0 (bypassed!)
            0,                           // 0x8000_040c: nop (branch target)
            j_op(3, LOADER_VA),          // 0x8000_0410: jal loader
            0,                           // 0x8000_0414: nop
        ];
        assert_eq!(run_slice(&bypass_mid, 4), None);

        // 5. `jal` writes `$ra = call_pc + 8` before its delay slot executes,
        //    so `addiu ra, zero, 0; jal loader; sltiu a0, ra, 1` evaluates to 0
        //    on hardware/runtime and MUST NOT invent selector 1.
        let jal_ra_delay = [
            i_op(9, 0, 31, 0),           // 0x8000_0400: addiu ra, zero, 0
            j_op(3, LOADER_VA),          // 0x8000_0404: jal loader (ra = 0x8000_040c)
            i_op(11, 31, 4, 1),          // 0x8000_0408: sltiu a0, ra, 1 -> 0
        ];
        assert_eq!(run_slice(&jal_ra_delay, 1), Some(0));

        // 6. Positive control: branch targets `jal loader`, but `$a0` is set
        //    from `$zero` in the delay slot itself (dominates every path).
        let delay_slot_dom = [
            i_op(4, 16, 0, 1),           // 0x8000_0400: beq s0, zero, +1 -> 0x8000_0408 (jal)
            0,                           // 0x8000_0404: nop
            j_op(3, LOADER_VA),          // 0x8000_0408: jal loader
            i_op(9, 0, 4, 1),            // 0x8000_040c: addiu a0, zero, 1
        ];
        assert_eq!(run_slice(&delay_slot_dom, 2), Some(1));

        // 7. Positive control: straight-line `li a0, 0; jal loader; nop` with
        //    no bypassing branch succeeds.
        let straight_line = [
            i_op(9, 0, 4, 0),            // addiu a0, zero, 0
            j_op(3, LOADER_VA),          // jal loader
            0,                           // nop
        ];
        assert_eq!(run_slice(&straight_line, 1), Some(0));
    }

    #[derive(Default)]
    struct TestDecoderQuirks {
        early_return_gt: Option<u32>,
        early_return_page_aligned_dst: bool,
        skip_final_byte: bool,
        return_jump_va: Option<u32>,
    }

    /// Emit a clean-room MIPS32 decoder for flat-table RNC method 1 streams
    /// generated by `encode_rnc1_stream`, optionally injecting soundness
    /// failure modes to test rejection paths.
    fn emit_test_flat_rnc1_decoder(base_va: u32, quirks: TestDecoderQuirks) -> Vec<u32> {
        let mut out = Vec::<u32>::new();
        let mut patch_b: Vec<(usize, u32, u32, u32, &str)> = Vec::new();
        let mut patch_j: Vec<(usize, u32, &str)> = Vec::new();
        let mut labels = BTreeMap::<&str, usize>::new();

        let emit = |out: &mut Vec<u32>, w: u32| -> usize {
            let idx = out.len();
            out.push(w);
            idx
        };

        // Prologue: preserve $ra, $s0..$s4
        emit(&mut out, i_op(9, 29, 29, -32));
        emit(&mut out, i_op(43, 29, 31, 28));
        emit(&mut out, i_op(43, 29, 16, 24));
        emit(&mut out, i_op(43, 29, 17, 20));
        emit(&mut out, i_op(43, 29, 18, 16));
        emit(&mut out, i_op(43, 29, 19, 12));
        emit(&mut out, i_op(43, 29, 20, 8));

        if quirks.early_return_page_aligned_dst {
            // Return early without writing if (dst_va & 0xfff) == 0.
            emit(&mut out, i_op(12, 5, 14, 0x0fff)); // andi t6, a1, 0x0fff
            let idx = emit(&mut out, 0);
            patch_b.push((idx, 4, 14, 0, "epilogue")); // beq t6, zero, epilogue
            emit(&mut out, 0);
        }

        if let Some(cap) = quirks.early_return_gt {
            // Load big-endian unpacked_len from 4(a0)..7(a0) into t6 (14).
            emit(&mut out, i_op(36, 4, 14, 4));
            emit(&mut out, shift_op(14, 14, 24, 0));
            emit(&mut out, i_op(36, 4, 15, 5));
            emit(&mut out, shift_op(15, 15, 16, 0));
            emit(&mut out, r_op(14, 15, 14, 0x25));
            emit(&mut out, i_op(36, 4, 15, 6));
            emit(&mut out, shift_op(15, 15, 8, 0));
            emit(&mut out, r_op(14, 15, 14, 0x25));
            emit(&mut out, i_op(36, 4, 15, 7));
            emit(&mut out, r_op(14, 15, 14, 0x25));
            emit(&mut out, i_op(11, 14, 15, (cap + 1) as i16)); // sltiu t7, t6, cap + 1
            let idx = emit(&mut out, 0);
            patch_b.push((idx, 4, 15, 0, "epilogue")); // beq t7, zero, epilogue
            emit(&mut out, 0);
        }

        // chunks = lbu 17(a0) -> s0 (16); in_ptr = a0 + 18 -> t2 (10); out_ptr = a1 -> t3 (11)
        emit(&mut out, i_op(36, 4, 16, 17));
        emit(&mut out, i_op(9, 4, 10, 18));
        emit(&mut out, r_op(5, 0, 11, 0x21));
        emit(&mut out, r_op(0, 0, 8, 0x21)); // buf = 0 (t0)
        emit(&mut out, r_op(0, 0, 9, 0x21)); // bits = 0 (t1)
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 3, "read_bits"));
        emit(&mut out, i_op(9, 0, 6, 2)); // a2 = 2 (skip lock/pack)

        labels.insert("chunk_loop", out.len());
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 4, 16, 0, "epilogue")); // beq s0, zero, epilogue
        emit(&mut out, 0);

        // Skip three 69-bit flat Huffman tables (207 bits = 23 * 9 bits).
        emit(&mut out, i_op(9, 0, 18, 23)); // s2 = 23
        labels.insert("skip_tbl", out.len());
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 3, "read_bits"));
        emit(&mut out, i_op(9, 0, 6, 9)); // a2 = 9
        emit(&mut out, i_op(9, 18, 18, -1));
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 5, 18, 0, "skip_tbl")); // bne s2, zero, skip_tbl
        emit(&mut out, 0);

        // subchunks = read_bits(16) -> s1 (17)
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 3, "read_bits"));
        emit(&mut out, i_op(9, 0, 6, 16));
        emit(&mut out, r_op(2, 0, 17, 0x21));

        labels.insert("subchunk_loop", out.len());
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 4, 17, 0, "next_chunk")); // beq s1, zero, next_chunk
        emit(&mut out, 0);

        // raw_len = read_flat_value() -> v0 (2)
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 3, "read_flat_value"));
        emit(&mut out, 0);

        labels.insert("raw_copy", out.len());
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 4, 2, 0, "after_raw")); // beq v0, zero, after_raw
        emit(&mut out, 0);
        emit(&mut out, i_op(36, 10, 14, 0)); // lbu t6, 0(t2)
        if quirks.skip_final_byte {
            // Skip storing the very last literal byte of the final subchunk.
            emit(&mut out, i_op(9, 16, 15, -1));
            let idx = emit(&mut out, 0);
            patch_b.push((idx, 5, 15, 0, "raw_store")); // bne s0-1, 0, raw_store
            emit(&mut out, 0);
            emit(&mut out, i_op(9, 17, 15, -1));
            let idx = emit(&mut out, 0);
            patch_b.push((idx, 5, 15, 0, "raw_store")); // bne s1-1, 0, raw_store
            emit(&mut out, 0);
            emit(&mut out, i_op(9, 2, 15, -1));
            let idx = emit(&mut out, 0);
            patch_b.push((idx, 4, 15, 0, "after_raw")); // beq v0-1, 0, after_raw
            emit(&mut out, 0);
        }
        labels.insert("raw_store", out.len());
        emit(&mut out, i_op(40, 11, 14, 0)); // sb  t6, 0(t3)
        emit(&mut out, i_op(9, 10, 10, 1)); // addiu t2, t2, 1
        emit(&mut out, i_op(9, 11, 11, 1)); // addiu t3, t3, 1
        emit(&mut out, i_op(9, 2, 2, -1)); // addiu v0, v0, -1
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 2, "raw_copy"));
        emit(&mut out, 0);

        labels.insert("after_raw", out.len());
        emit(&mut out, i_op(9, 17, 17, -1)); // subchunks -= 1
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 4, 17, 0, "next_chunk")); // beq s1, zero, next_chunk
        emit(&mut out, 0);

        // dist = read_flat_value() + 1 -> s2 (18)
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 3, "read_flat_value"));
        emit(&mut out, 0);
        emit(&mut out, i_op(9, 2, 18, 1));

        // match_len = read_flat_value() + 2 -> v0 (2)
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 3, "read_flat_value"));
        emit(&mut out, 0);
        emit(&mut out, i_op(9, 2, 2, 2));
        emit(&mut out, r_op(11, 18, 12, 0x23)); // subu t4, t3, s2

        labels.insert("backref_copy", out.len());
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 4, 2, 0, "subchunk_loop")); // beq v0, zero, subchunk_loop
        emit(&mut out, 0);
        emit(&mut out, i_op(36, 12, 14, 0)); // lbu t6, 0(t4)
        emit(&mut out, i_op(40, 11, 14, 0)); // sb  t6, 0(t3)
        emit(&mut out, i_op(9, 12, 12, 1));
        emit(&mut out, i_op(9, 11, 11, 1));
        emit(&mut out, i_op(9, 2, 2, -1));
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 2, "backref_copy"));
        emit(&mut out, 0);

        labels.insert("next_chunk", out.len());
        emit(&mut out, i_op(9, 16, 16, -1));
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 2, "chunk_loop"));
        emit(&mut out, 0);

        labels.insert("epilogue", out.len());
        emit(&mut out, i_op(35, 29, 20, 8));
        emit(&mut out, i_op(35, 29, 19, 12));
        emit(&mut out, i_op(35, 29, 18, 16));
        emit(&mut out, i_op(35, 29, 17, 20));
        emit(&mut out, i_op(35, 29, 16, 24));
        emit(&mut out, i_op(35, 29, 31, 28));
        if let Some(target_va) = quirks.return_jump_va {
            emit(&mut out, j_op(2, target_va)); // j target_va
            emit(&mut out, i_op(9, 29, 29, 32));
        } else {
            emit(&mut out, 0x03e0_0008); // jr ra
            emit(&mut out, i_op(9, 29, 29, 32));
        }

        // read_flat_value() -> v0 (saves return address in s4 (20), extra_bits in s3 (19))
        labels.insert("read_flat_value", out.len());
        emit(&mut out, r_op(31, 0, 20, 0x21)); // addu s4, ra, zero
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 3, "read_bits"));
        emit(&mut out, i_op(9, 0, 6, 4)); // a2 = 4
        // Reverse 4 bits of v0 into t6 (14):
        emit(&mut out, i_op(12, 2, 14, 1));
        emit(&mut out, shift_op(14, 14, 3, 0));
        emit(&mut out, i_op(12, 2, 15, 2));
        emit(&mut out, shift_op(15, 15, 1, 0));
        emit(&mut out, r_op(14, 15, 14, 0x25));
        emit(&mut out, i_op(12, 2, 15, 4));
        emit(&mut out, shift_op(15, 15, 1, 2));
        emit(&mut out, r_op(14, 15, 14, 0x25));
        emit(&mut out, i_op(12, 2, 15, 8));
        emit(&mut out, shift_op(15, 15, 3, 2));
        emit(&mut out, r_op(14, 15, 14, 0x25));
        emit(&mut out, i_op(11, 14, 15, 2)); // sltiu t7, t6, 2
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 4, 15, 0, "rfv_extra")); // beq t7, zero, rfv_extra
        emit(&mut out, r_op(14, 0, 2, 0x21)); // v0 = sym
        emit(&mut out, r_op(20, 0, 0, 0x08)); // jr s4
        emit(&mut out, 0);

        labels.insert("rfv_extra", out.len());
        emit(&mut out, i_op(9, 14, 19, -1)); // s3 = sym - 1
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 3, "read_bits"));
        emit(&mut out, r_op(19, 0, 6, 0x21)); // a2 = s3
        emit(&mut out, i_op(9, 0, 14, 1)); // t6 = 1
        emit(&mut out, r_op(19, 14, 14, 0x04)); // sllv t6, t6, s3
        emit(&mut out, r_op(2, 14, 2, 0x25)); // or v0, v0, t6
        emit(&mut out, r_op(20, 0, 0, 0x08)); // jr s4
        emit(&mut out, 0);

        // read_bits(a2 = count) -> v0 (uses t5=13, t6=14, t7=15; mutates t0=8, t1=9, t2=10)
        labels.insert("read_bits", out.len());
        emit(&mut out, r_op(0, 0, 2, 0x21)); // v0 = 0
        emit(&mut out, r_op(0, 0, 13, 0x21)); // t5 = 0
        labels.insert("rb_loop", out.len());
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 4, 13, 6, "rb_done")); // beq t5, a2, rb_done
        emit(&mut out, 0);
        let idx = emit(&mut out, 0);
        patch_b.push((idx, 5, 9, 0, "rb_have")); // bne t1, zero, rb_have
        emit(&mut out, 0);
        emit(&mut out, i_op(36, 10, 14, 0)); // lbu t6, 0(t2)
        emit(&mut out, i_op(36, 10, 15, 1)); // lbu t7, 1(t2)
        emit(&mut out, i_op(9, 10, 10, 2)); // addiu t2, t2, 2
        emit(&mut out, shift_op(15, 15, 8, 0)); // sll t7, t7, 8
        emit(&mut out, r_op(14, 15, 8, 0x25)); // or t0, t6, t7
        emit(&mut out, i_op(9, 0, 9, 16)); // t1 = 16
        labels.insert("rb_have", out.len());
        emit(&mut out, i_op(12, 8, 14, 1)); // andi t6, t0, 1
        emit(&mut out, shift_op(8, 8, 1, 2)); // srl t0, t0, 1
        emit(&mut out, i_op(9, 9, 9, -1)); // addiu t1, t1, -1
        emit(&mut out, r_op(13, 14, 14, 0x04)); // sllv t6, t6, t5
        emit(&mut out, r_op(2, 14, 2, 0x25)); // or v0, v0, t6
        emit(&mut out, i_op(9, 13, 13, 1)); // addiu t5, t5, 1
        let idx = emit(&mut out, 0);
        patch_j.push((idx, 2, "rb_loop"));
        emit(&mut out, 0);
        labels.insert("rb_done", out.len());
        emit(&mut out, 0x03e0_0008); // jr ra
        emit(&mut out, 0);

        for (idx, op, rs, rt, target) in patch_b {
            let target_idx = labels[target];
            let off = (target_idx as isize - (idx as isize + 1)) as i16;
            out[idx] = i_op(op, rs, rt, off);
        }
        for (idx, op, target) in patch_j {
            let target_va = base_va + (labels[target] as u32) * 4;
            out[idx] = j_op(op, target_va);
        }
        out
    }

    #[test]
    fn guest_rnc1_verifier_proves_actual_stream_equivalence_and_rejects_defective_decoders() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static PRIOR_READ_EVENTS: AtomicUsize = AtomicUsize::new(0);
        static PRIOR_WRITE_EVENTS: AtomicUsize = AtomicUsize::new(0);
        fn sentinel_read_observer(_: GuestReadEvent) {
            PRIOR_READ_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        fn sentinel_write_observer(_: GuestWriteEvent) {
            PRIOR_WRITE_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        PRIOR_READ_EVENTS.store(0, Ordering::Relaxed);
        PRIOR_WRITE_EVENTS.store(0, Ordering::Relaxed);

        const PAGE_ALIGNED_DST: u32 = 0x800d_0000;
        const UNALIGNED_DST: u32 = 0x800d_0040;
        const SHADOW_TAIL_DST: u32 = BOOT_VA + 0x1000;

        let small_stream = encode_rnc1_stream(&[Rnc1ChunkSpec {
            subchunks: vec![(b"fn64-small-probe", Some((5, 5))), (b"!", None)],
        }]);
        let small_expected =
            materialize_rnc1_stream(&small_stream, 0, Rnc1Limits::default()).unwrap();
        assert!(small_expected.bytes.len() <= 64);

        // Actual multi-chunk >64-byte stream with literals, overlapping
        // backreferences, and trailing DMA padding.
        let mut large_dma = encode_rnc1_stream(&[
            Rnc1ChunkSpec {
                subchunks: vec![
                    (b"0123456789ABCDEF-chunk0-", Some((8, 24))),
                    (b"MIDDLE", Some((6, 18))),
                    (b"END0", None),
                ],
            },
            Rnc1ChunkSpec {
                subchunks: vec![
                    (b"chunk1-payload-bytes-", Some((5, 25))),
                    (b"TAIL!", None),
                ],
            },
        ]);
        large_dma.extend_from_slice(&[0xee; 24]); // trailing DMA padding
        let large_expected =
            materialize_rnc1_stream(&large_dma, 0, Rnc1Limits::default()).unwrap();
        assert!(
            large_expected.bytes.len() > 64,
            "large stream must exceed 64 bytes, got {}",
            large_expected.bytes.len()
        );

        // Stream whose final expected byte equals `PROBE_GUARD_BYTE` (0xa5),
        // used to prove that omitting the final write cannot hide behind the
        // pre-filled destination buffer.
        let trailing_a5_tail = [b'O', b'K', PROBE_GUARD_BYTE];
        let trailing_a5_stream = encode_rnc1_stream(&[Rnc1ChunkSpec {
            subchunks: vec![
                (b"coverage-check-", Some((5, 5))),
                (&trailing_a5_tail, None),
            ],
        }]);
        let trailing_a5_expected =
            materialize_rnc1_stream(&trailing_a5_stream, 0, Rnc1Limits::default()).unwrap();
        assert_eq!(trailing_a5_expected.bytes.last().copied(), Some(PROBE_GUARD_BYTE));

        let build_boot = |quirks: TestDecoderQuirks| -> Vec<u8> {
            let words = emit_test_flat_rnc1_decoder(BOOT_VA, quirks);
            let mut bytes = vec![0u8; 0x2000];
            for (i, &w) in words.iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
            }
            bytes
        };

        // Install counting sentinel observers beforehand and verify:
        // (a) zero setup/teardown reads or writes leak to prior observers, and
        // (b) both callbacks are restored verbatim afterward.
        let prev_r = set_read_observer(Some(sentinel_read_observer));
        let prev_w = set_write_observer(Some(sentinel_write_observer));

        // 1. Faithful guest decoder passes at page-aligned dst_va, non-aligned
        //    dst_va, and shadowed-boot tail dst_va.
        let good_boot = build_boot(TestDecoderQuirks::default());
        let mut good_verifier = GuestRnc1DecoderVerifier::new(BOOT_VA, &good_boot).unwrap();
        good_verifier
            .verify_stream(BOOT_VA, PAGE_ALIGNED_DST, &small_stream, &small_expected.bytes)
            .expect("faithful guest decoder must match small stream at actual dst_va");
        good_verifier
            .verify_stream(BOOT_VA, PAGE_ALIGNED_DST, &large_dma, &large_expected.bytes)
            .expect("faithful guest decoder must match >64-byte DMA stream at actual dst_va");
        good_verifier
            .verify_stream(BOOT_VA, SHADOW_TAIL_DST, &large_dma, &large_expected.bytes)
            .expect("faithful guest decoder must match in-place shadowed-boot dst_va");

        // Confirm zero leaked events and verbatim observer restoration.
        assert_eq!(PRIOR_READ_EVENTS.load(Ordering::Relaxed), 0);
        assert_eq!(PRIOR_WRITE_EVENTS.load(Ordering::Relaxed), 0);
        let after_r = set_read_observer(prev_r);
        let after_w = set_write_observer(prev_w);
        assert_eq!(
            after_r.map(|f| f as usize),
            Some(sentinel_read_observer as *const () as usize)
        );
        assert_eq!(
            after_w.map(|f| f as usize),
            Some(sentinel_write_observer as *const () as usize)
        );

        // 2. Buggy guest decoder returning early when unpacked_len > 64 passes
        //    <=64-byte probes yet MUST be rejected on the actual >64-byte DMA stream.
        let buggy_gt64_boot = build_boot(TestDecoderQuirks {
            early_return_gt: Some(64),
            ..Default::default()
        });
        let mut buggy_gt64 = GuestRnc1DecoderVerifier::new(BOOT_VA, &buggy_gt64_boot).unwrap();
        buggy_gt64
            .verify_stream(BOOT_VA, PAGE_ALIGNED_DST, &small_stream, &small_expected.bytes)
            .expect("buggy >64 decoder still passes <=64-byte stream");
        let err = buggy_gt64
            .verify_stream(BOOT_VA, PAGE_ALIGNED_DST, &large_dma, &large_expected.bytes)
            .expect_err("buggy decoder returning early on >64 bytes MUST be rejected");
        assert!(
            err.contains("did not write every destination byte") || err.contains("output mismatch"),
            "unexpected rejection reason: {err}"
        );

        // 3. Buggy guest decoder returning early when (dst_va & 0xfff) == 0
        //    passes at a non-page-aligned address yet MUST be rejected at the
        //    actual page-aligned destination `0x800d_0000`.
        let buggy_align_boot = build_boot(TestDecoderQuirks {
            early_return_page_aligned_dst: true,
            ..Default::default()
        });
        let mut buggy_align = GuestRnc1DecoderVerifier::new(BOOT_VA, &buggy_align_boot).unwrap();
        buggy_align
            .verify_stream(BOOT_VA, UNALIGNED_DST, &small_stream, &small_expected.bytes)
            .expect("page-aligned-buggy decoder still passes non-page-aligned dst_va");
        let err = buggy_align
            .verify_stream(BOOT_VA, PAGE_ALIGNED_DST, &small_stream, &small_expected.bytes)
            .expect_err("decoder returning early on page-aligned dst_va MUST be rejected");
        assert!(
            err.contains("did not write every destination byte") || err.contains("output mismatch"),
            "unexpected rejection reason: {err}"
        );

        // 4. Buggy guest decoder skipping the final expected `0xa5` byte leaves
        //    matching pre-filled bytes in RDRAM yet MUST be rejected by exact
        //    destination byte-write coverage tracking.
        let buggy_cov_boot = build_boot(TestDecoderQuirks {
            skip_final_byte: true,
            ..Default::default()
        });
        let mut buggy_cov = GuestRnc1DecoderVerifier::new(BOOT_VA, &buggy_cov_boot).unwrap();
        let err = buggy_cov
            .verify_stream(
                BOOT_VA,
                PAGE_ALIGNED_DST,
                &trailing_a5_stream,
                &trailing_a5_expected.bytes,
            )
            .expect_err("decoder omitting final expected 0xa5 byte MUST be rejected");
        assert!(
            err.contains("did not write every destination byte"),
            "expected write-coverage rejection, got: {err}"
        );
    }

    #[test]
    fn guest_rnc1_verifier_preserves_caller_writer_session_and_observers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static CALLER_READS: AtomicUsize = AtomicUsize::new(0);
        static CALLER_WRITES: AtomicUsize = AtomicUsize::new(0);
        fn caller_read(_: GuestReadEvent) {
            CALLER_READS.fetch_add(1, Ordering::Relaxed);
        }
        fn caller_write(_: GuestWriteEvent) {
            CALLER_WRITES.fetch_add(1, Ordering::Relaxed);
        }
        fn executable_changed(_: GuestWriteEvent) -> fn64_cpu_runtime::GuestWriteBoundary {
            fn64_cpu_runtime::GuestWriteBoundary::ExecutableChanged
        }

        CALLER_READS.store(0, Ordering::Relaxed);
        CALLER_WRITES.store(0, Ordering::Relaxed);

        let stream = encode_rnc1_stream(&[Rnc1ChunkSpec {
            subchunks: vec![(b"isolated-host-check-", Some((6, 6))), (b"OK", None)],
        }]);
        let expected = materialize_rnc1_stream(&stream, 0, Rnc1Limits::default()).unwrap();
        let words = emit_test_flat_rnc1_decoder(BOOT_VA, TestDecoderQuirks::default());
        let mut boot = vec![0u8; 0x2000];
        for (i, &w) in words.iter().enumerate() {
            boot[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }

        let prev_b = fn64_cpu_runtime::set_guest_write_boundary_observer(Some(executable_changed));
        fn64_cpu_runtime::notify_cpu_instruction_store(0x4000, 4);
        let token_before = fn64_cpu_runtime::guest_write_token(0x4000, 4);
        let prev_r = set_read_observer(Some(caller_read));
        let prev_w = set_write_observer(Some(caller_write));

        let result = verify_guest_rnc1_streams_isolated(
            BOOT_VA,
            &boot,
            &[GuestRnc1StreamCheck {
                decoder_pc: BOOT_VA,
                dst_va: BOOT_VA + 0x1000,
                dma_bytes: &stream,
                expected_bytes: &expected.bytes,
            }],
        );

        let token_after = fn64_cpu_runtime::guest_write_token(0x4000, 4);
        let pending_boundary = fn64_cpu_runtime::take_executable_write_boundary();
        let after_b = fn64_cpu_runtime::set_guest_write_boundary_observer(prev_b);
        let after_r = set_read_observer(prev_r);
        let after_w = set_write_observer(prev_w);

        assert!(result.is_ok(), "isolated verification failed: {result:?}");
        assert_eq!(CALLER_READS.load(Ordering::Relaxed), 0);
        assert_eq!(CALLER_WRITES.load(Ordering::Relaxed), 0);
        assert_eq!(token_after, token_before);
        assert!(pending_boundary);
        assert!(after_b.is_some());
        assert_eq!(
            after_r.map(|f| f as usize),
            Some(caller_read as *const () as usize)
        );
        assert_eq!(
            after_w.map(|f| f as usize),
            Some(caller_write as *const () as usize)
        );
    }

    #[test]
    fn guest_rnc1_verifier_rejects_delay_slot_outside_resident_boot() {
        const SHADOW_DST: u32 = BOOT_VA + 0x1000;
        // Payload starts with 0x0000_0000 (`nop`) so executing `jr $ra` at
        // `SHADOW_DST - 4` would fetch `nop` from destination memory and return
        // cleanly if the delay-slot PC were not checked against resident bounds.
        let payload_head = [0u8, 0, 0, 0, b'T', b'E', b'S', b'T'];
        let stream = encode_rnc1_stream(&[Rnc1ChunkSpec {
            subchunks: vec![(&payload_head, Some((4, 4))), (b"!", None)],
        }]);
        let expected = materialize_rnc1_stream(&stream, 0, Rnc1Limits::default()).unwrap();

        let build_boundary_boot = |jr_ra_va: u32| -> Vec<u8> {
            let words = emit_test_flat_rnc1_decoder(
                BOOT_VA,
                TestDecoderQuirks {
                    return_jump_va: Some(jr_ra_va),
                    ..Default::default()
                },
            );
            let mut boot = vec![0u8; 0x2000];
            for (i, &w) in words.iter().enumerate() {
                boot[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
            }
            let off = (jr_ra_va - BOOT_VA) as usize;
            boot[off..off + 4].copy_from_slice(&0x03e0_0008u32.to_be_bytes()); // jr $ra
            boot
        };

        // 1. `jr $ra` at `resident_va_end - 4` (`SHADOW_DST - 4`) puts its
        //    delay slot at `SHADOW_DST` (outside resident boot) -> MUST reject.
        let bad_boot = build_boundary_boot(SHADOW_DST - 4);
        let err = verify_guest_rnc1_streams_isolated(
            BOOT_VA,
            &bad_boot,
            &[GuestRnc1StreamCheck {
                decoder_pc: BOOT_VA,
                dst_va: SHADOW_DST,
                dma_bytes: &stream,
                expected_bytes: &expected.bytes,
            }],
        )
        .expect_err("jr $ra at resident_va_end - 4 must be rejected");
        assert!(
            err.contains("delay slot") && err.contains("outside resident boot"),
            "expected delay-slot bounds rejection, got: {err}"
        );

        // 2. Control: `jr $ra; nop` at `resident_va_end - 8` keeps both primary
        //    and delay slot strictly inside resident boot -> passes.
        let good_boot = build_boundary_boot(SHADOW_DST - 8);
        verify_guest_rnc1_streams_isolated(
            BOOT_VA,
            &good_boot,
            &[GuestRnc1StreamCheck {
                decoder_pc: BOOT_VA,
                dst_va: SHADOW_DST,
                dma_bytes: &stream,
                expected_bytes: &expected.bytes,
            }],
        )
        .expect("jr $ra; nop strictly inside resident boot must pass");
    }
}
