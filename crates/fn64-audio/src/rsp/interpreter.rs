//! General clean-room RSP instruction interpreter.
//!
//! The decoder, scalar semantics, vector operations, and delay-slot rules are
//! the same typed components used by the Rust RSP recompiler. This runner is
//! the universal fallback for an IMEM generation that has no digest-selected
//! HLE or precompiled translation. Encodings and behavior come from the public
//! SGI *Nintendo 64 RSP Programmer's Guide* and MIT Rabbitizer tables; no GPL
//! runtime implementation was consulted.

mod counted_wait;
mod poll;
pub use counted_wait::RspCountedWait;
pub use poll::{RspPoll, RspSliceWait};

use super::context::RspExitReason;
use super::decode::{
    decode, AluImmOp, AluRegOp, BranchOp, BranchZOp, Instr, LoadOp, ShiftOp, StoreOp,
};
use super::ops::{dispatch, OpInvocation, OpStatus};
use super::pipeline::{OpTiming, Slot};
use super::recomp::runtime::{RspDpEndStep, RspMachine};
use super::recomp::{trap_delay_slot_control, trap_imem_overrun, trap_unknown, trap_unknown_vu};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    OnceLock,
};

static EXEC_TRACE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, PartialEq, Eq)]
enum RspExecutionTrace {
    Disabled,
    Enabled {
        instruction_limit: u64,
        gprs: Box<[u8]>,
    },
}

fn rsp_execution_trace() -> &'static RspExecutionTrace {
    static CONFIG: OnceLock<RspExecutionTrace> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let enabled = crate::diag_env::diag_env_present("RSP_TRACE_EXEC");
        if !enabled {
            return RspExecutionTrace::Disabled;
        }
        let raw_limit = crate::diag_env::diag_env("RSP_TRACE_EXEC_LIMIT");
        let raw_gprs = crate::diag_env::diag_env("RSP_TRACE_EXEC_GPRS");
        parse_rsp_execution_trace(true, raw_limit.as_deref(), raw_gprs.as_deref())
    })
}

fn parse_rsp_execution_trace(
    enabled: bool,
    raw_limit: Option<&str>,
    raw_gprs: Option<&str>,
) -> RspExecutionTrace {
    if !enabled {
        return RspExecutionTrace::Disabled;
    }
    let instruction_limit = raw_limit
        .map(|raw| {
            raw.parse::<u64>()
                .unwrap_or_else(|_| panic!("RSP_TRACE_EXEC_LIMIT must be an integer, got {raw:?}"))
        })
        .unwrap_or(u64::MAX);
    let gprs = raw_gprs
        .map(|raw| {
            raw.split(',')
                .map(|field| {
                    let register = field.trim().parse::<u8>().unwrap_or_else(|_| {
                        panic!(
                            "RSP_TRACE_EXEC_GPRS must be comma-separated register indices, got {raw:?}"
                        )
                    });
                    assert!(
                        register < 32,
                        "RSP_TRACE_EXEC_GPRS register index must be below 32, got {register}"
                    );
                    register
                })
                .collect::<Box<[_]>>()
        })
        .unwrap_or_default();
    RspExecutionTrace::Enabled {
        instruction_limit,
        gprs,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterpreterResult {
    pub reason: RspExitReason,
    pub pc: u32,
    pub steps: u64,
    /// RCP clock cycles the executed instructions take on hardware issue
    /// rules ([`super::pipeline`]); DMA time is not included.
    pub rsp_cycles: u64,
}

/// Byte length of one complete RSP IMEM bank (4 KiB).
pub const IMEM_BYTES: usize = 4096;
/// Word count of one complete RSP IMEM bank (1,024 32-bit instructions).
pub const IMEM_WORDS: usize = 1024;

/// Strongly-typed pre-decoded 4 KiB RSP IMEM image ready for repeated
/// zero-allocation execution via [`run_cached_imem`].
#[derive(Clone, Debug)]
pub struct CachedImemProgram {
    raw_bytes: Box<[u8; IMEM_BYTES]>,
    words: Box<[u32; IMEM_WORDS]>,
    decoded: Box<[Instr; IMEM_WORDS]>,
    /// Interleaved `(Instr, OpTiming)` table for single-cache-line fetch in the
    /// hot interpreter loop.
    ops: Box<[(Instr, OpTiming); IMEM_WORDS]>,
    fast_hash: u64,
}

impl CachedImemProgram {
    /// Decodes one complete big-endian 4 KiB IMEM image once.
    pub fn from_be_bytes(imem: &[u8; IMEM_BYTES]) -> Self {
        let fast_hash = hash_imem_words_fnv64(imem);
        let mut words = Box::new([0u32; IMEM_WORDS]);
        for (dst, chunk) in words.iter_mut().zip(imem.chunks_exact(4)) {
            *dst = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        let mut decoded = Box::new([Instr::Nop; IMEM_WORDS]);
        let mut ops = Box::new([(Instr::Nop, OpTiming::of(&Instr::Nop)); IMEM_WORDS]);
        for (i, ((&word, dst), op_slot)) in words
            .iter()
            .zip(decoded.iter_mut())
            .zip(ops.iter_mut())
            .enumerate()
        {
            let instr = decode(word, 0x1000 + (i as u32) * 4);
            *dst = instr;
            *op_slot = (instr, OpTiming::of(&instr));
        }
        Self {
            raw_bytes: Box::new(*imem),
            words,
            decoded,
            ops,
            fast_hash,
        }
    }

    /// Number of 32-bit instructions in this IMEM image (`1024`).
    pub const fn word_count(&self) -> usize {
        IMEM_WORDS
    }

    fn matches(&self, imem: &[u8; IMEM_BYTES], fast_hash: u64) -> bool {
        self.fast_hash == fast_hash && *self.raw_bytes == *imem
    }
}

/// Result of looking up a 4 KiB IMEM image in [`ImemProgramCache`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ImemCacheLookup {
    Hit,
    Miss,
}

/// Bounded MRU cache of pre-decoded [`CachedImemProgram`]s keyed by exact 4 KiB
/// IMEM byte equality (pre-filtered by 64-bit word-wise FNV hash — 100% collision-free).
#[derive(Debug, Default)]
pub struct ImemProgramCache {
    entries: Vec<std::sync::Arc<CachedImemProgram>>,
    hits: u64,
    misses: u64,
}

impl ImemProgramCache {
    const MAX_ENTRIES: usize = 64;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_or_compile(
        &mut self,
        imem: &[u8; IMEM_BYTES],
    ) -> std::sync::Arc<CachedImemProgram> {
        self.get_or_compile_with_status(imem).0
    }

    pub fn get_or_compile_with_status(
        &mut self,
        imem: &[u8; IMEM_BYTES],
    ) -> (std::sync::Arc<CachedImemProgram>, ImemCacheLookup) {
        let hash = hash_imem_words_fnv64(imem);
        if let Some(pos) = self.entries.iter().position(|p| p.matches(imem, hash)) {
            self.hits = self.hits.saturating_add(1);
            if pos != 0 {
                let entry = self.entries.remove(pos);
                self.entries.insert(0, entry);
            }
            return (std::sync::Arc::clone(&self.entries[0]), ImemCacheLookup::Hit);
        }
        self.misses = self.misses.saturating_add(1);
        let program = std::sync::Arc::new(CachedImemProgram::from_be_bytes(imem));
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.pop();
        }
        self.entries.insert(0, std::sync::Arc::clone(&program));
        (program, ImemCacheLookup::Miss)
    }

    pub const fn hits(&self) -> u64 {
        self.hits
    }

    pub const fn misses(&self) -> u64 {
        self.misses
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Fast 64-bit 4-way unrolled FNV-style hash used solely as a pre-filter before
/// exact 4 KiB byte comparison in [`CachedImemProgram::matches`].
fn hash_imem_words_fnv64(bytes: &[u8; IMEM_BYTES]) -> u64 {
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut h0 = 0xcbf2_9ce4_8422_2325u64;
    let mut h1 = 0x8422_2325_cbf2_9ce4u64;
    let mut h2 = 0x9e37_79b9_7f4a_7c15u64;
    let mut h3 = 0xbf58_476d_1ce4_e5b9u64;
    for chunk in bytes.chunks_exact(32) {
        let w0 = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        let w2 = u64::from_le_bytes(chunk[16..24].try_into().unwrap());
        let w3 = u64::from_le_bytes(chunk[24..32].try_into().unwrap());
        h0 = (h0 ^ w0).wrapping_mul(PRIME);
        h1 = (h1 ^ w1).wrapping_mul(PRIME);
        h2 = (h2 ^ w2).wrapping_mul(PRIME);
        h3 = (h3 ^ w3).wrapping_mul(PRIME);
    }
    ((h0 ^ h1.rotate_left(17)).wrapping_mul(PRIME)) ^ (h2 ^ h3.rotate_left(31))
}

/// Execute one pre-decoded [`CachedImemProgram`] from `pc` until an
/// architectural exit or `step_budget` is exhausted, with zero IMEM allocations
/// and zero per-call instruction decoding.
pub fn run_cached_imem(
    program: &CachedImemProgram,
    pc: u32,
    machine: &mut RspMachine<'_>,
    step_budget: u64,
) -> InterpreterResult {
    let trace_active = !crate::rsp::recomp::content_safe_diagnostics()
        && matches!(rsp_execution_trace(), RspExecutionTrace::Enabled { .. });
    if !trace_active {
        return run_cached_imem_fast(program.ops.as_ref(), pc, machine, step_budget);
    }
    run_predecoded_imem(
        program.words.as_slice(),
        program.decoded.as_slice(),
        |idx| program.ops.get(idx).map(|(_, timing)| timing),
        pc,
        machine,
        step_budget,
    )
}

/// Fast path for [`run_cached_imem`] over a full 4 KiB IMEM bank when execution
/// tracing is inactive: eliminates per-step trace/bounds checks and hoists the
/// one-shot `resume_delay` check out of the instruction loop.
fn run_cached_imem_fast(
    ops: &[(Instr, OpTiming); IMEM_WORDS],
    pc: u32,
    machine: &mut RspMachine<'_>,
    step_budget: u64,
) -> InterpreterResult {
    assert!(step_budget > 0, "RSP interpreter budget must be nonzero");

    let mut pc = if machine.ctx.resume_address != 0 {
        let resume = canonical_rsp_pc(machine.ctx.resume_address);
        machine.ctx.resume_address = 0;
        resume
    } else {
        canonical_rsp_pc(pc)
    };
    let step_base = machine.ctx.steps;
    let cycle_base = machine.pipeline.cycles();
    let mut steps = 0u64;

    if std::mem::take(&mut machine.ctx.resume_delay) {
        let idx = ((pc as usize) >> 2) & (IMEM_WORDS - 1);
        steps = 1;
        let target = machine.ctx.jump_target;
        let step = RspDpEndStep::new(step_base.saturating_add(1));
        let (delay_instr, ref delay_timing) = ops[idx];
        let reason = run_delay(machine, Some((delay_instr, delay_timing)), pc, target, step);
        machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
        return InterpreterResult {
            reason: reason.unwrap_or(RspExitReason::StepLimit),
            pc: target,
            steps,
            rsp_cycles: machine.pipeline.cycles() - cycle_base,
        };
    }

    let rcp_trace = fn64_runtime::rcp_trace::active();
    let single_step_budget = step_budget == 1;

    loop {
        if steps == step_budget {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return InterpreterResult {
                reason: RspExitReason::StepLimit,
                pc,
                steps,
                rsp_cycles: machine.pipeline.cycles() - cycle_base,
            };
        }
        let idx = ((pc as usize) >> 2) & (IMEM_WORDS - 1);
        steps += 1;
        let (instr, ref timing) = ops[idx];
        machine.issue_instruction(timing, pc, Slot::Sequential);
        let reason = match instr {
            Instr::Break => {
                machine.break_rsp();
                pc = next_pc(pc);
                Some(RspExitReason::Broke)
            }
            Instr::Nop => {
                pc = next_pc(pc);
                None
            }
            Instr::Lui { rt, imm } => {
                machine.set_reg(rt, (imm as u32) << 16);
                pc = next_pc(pc);
                None
            }
            Instr::AluImm { op, rt, rs, imm } => {
                exec_alu_imm(machine, op, rt, rs, imm);
                pc = next_pc(pc);
                None
            }
            Instr::AluReg { op, rd, rs, rt } => {
                exec_alu_reg(machine, op, rd, rs, rt);
                pc = next_pc(pc);
                None
            }
            Instr::Shift { op, rd, rt, sa } => {
                exec_shift(machine, op, rd, rt, sa as u32, None);
                pc = next_pc(pc);
                None
            }
            Instr::ShiftVar { op, rd, rt, rs } => {
                exec_shift(machine, op, rd, rt, 0, Some(rs));
                pc = next_pc(pc);
                None
            }
            Instr::Load { op, rt, base, off } => {
                exec_load(machine, op, rt, base, off);
                pc = next_pc(pc);
                None
            }
            Instr::Store { op, rt, base, off } => {
                exec_store(machine, op, rt, base, off);
                pc = next_pc(pc);
                None
            }
            Instr::Mfc0 { rt, cop0 } => {
                let value = machine.read_cp0(cop0);
                machine.set_reg(rt, value);
                pc = next_pc(pc);
                None
            }
            Instr::Mtc0 { rt, cop0 } => {
                let value = machine.reg(rt);
                if cop0 == 4 {
                    machine.record_signal_write(value);
                }
                let reason = machine.write_cp0_at_step(
                    cop0,
                    value,
                    RspDpEndStep::new(step_base.saturating_add(steps)),
                );
                if waits_for_host(reason) {
                    machine.ctx.resume_address = next_pc(pc);
                } else {
                    pc = next_pc(pc);
                }
                reason
            }
            Instr::Mfc2 { rt, vs, elem } => {
                let value = machine.mfc2(vs, elem);
                machine.set_reg(rt, value);
                pc = next_pc(pc);
                None
            }
            Instr::Mtc2 { rt, vs, elem } => {
                let value = machine.reg(rt);
                machine.mtc2(vs, elem, value);
                pc = next_pc(pc);
                None
            }
            Instr::Cfc2 { rt, cd } => {
                let value = machine.cfc2(cd);
                machine.set_reg(rt, value);
                pc = next_pc(pc);
                None
            }
            Instr::Ctc2 { rt, cd } => {
                let value = machine.reg(rt);
                machine.ctc2(cd, value);
                pc = next_pc(pc);
                None
            }
            Instr::VLoad {
                op,
                vt,
                elem,
                base,
                off,
            } => {
                let value = machine.reg(base);
                machine.vload(op, vt, elem, value, off);
                pc = next_pc(pc);
                None
            }
            Instr::VStore {
                op,
                vt,
                elem,
                base,
                off,
            } => {
                let value = machine.reg(base);
                machine.vstore(op, vt, elem, value, off);
                pc = next_pc(pc);
                None
            }
            Instr::Vu {
                op,
                vd,
                vs,
                vt,
                e,
                de,
            } => {
                let invocation = OpInvocation {
                    vd: vd as usize,
                    vs: vs as usize,
                    vt: vt as usize,
                    e: e as usize,
                    de: de as usize,
                    vs_index: vs as usize,
                };
                match dispatch(machine.vu(), op, invocation) {
                    OpStatus::Executed => {
                        pc = next_pc(pc);
                        None
                    }
                    OpStatus::Unimplemented(op) => Some(trap_unknown_vu(pc, op)),
                }
            }
            Instr::Branch { op, rs, rt, target } => {
                let taken = match op {
                    BranchOp::Beq => machine.reg(rs) == machine.reg(rt),
                    BranchOp::Bne => machine.reg(rs) != machine.reg(rt),
                };
                let resume = if taken {
                    target as u32
                } else {
                    canonical_rsp_pc(pc.wrapping_add(8))
                };
                if rcp_trace {
                    fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Branch {
                        pc,
                        taken,
                        resume,
                        cycle: machine.pipeline.cycles(),
                    });
                }
                let delay_pc = next_pc(pc);
                if single_step_budget
                    && machine.sp_status() & fn64_runtime::SP_STATUS_SINGLE_STEP != 0
                {
                    machine.ctx.jump_target = resume;
                    machine.ctx.resume_delay = true;
                    pc = delay_pc;
                    None
                } else {
                    let delay_idx = (idx + 1) & (IMEM_WORDS - 1);
                    let (delay_instr, ref delay_timing) = ops[delay_idx];
                    pc = resume;
                    run_delay(
                        machine,
                        Some((delay_instr, delay_timing)),
                        delay_pc,
                        resume,
                        RspDpEndStep::new(step_base.saturating_add(steps)),
                    )
                }
            }
            Instr::BranchZ {
                op,
                rs,
                target,
                link,
            } => {
                let value = machine.reg(rs) as i32;
                let taken = match op {
                    BranchZOp::Blez => value <= 0,
                    BranchZOp::Bgtz => value > 0,
                    BranchZOp::Bltz => value < 0,
                    BranchZOp::Bgez => value >= 0,
                };
                if let Some(ret) = link {
                    machine.set_reg(31, ret as u32);
                }
                let resume = if taken {
                    target as u32
                } else {
                    canonical_rsp_pc(pc.wrapping_add(8))
                };
                if rcp_trace {
                    fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Branch {
                        pc,
                        taken,
                        resume,
                        cycle: machine.pipeline.cycles(),
                    });
                }
                let delay_pc = next_pc(pc);
                if single_step_budget
                    && machine.sp_status() & fn64_runtime::SP_STATUS_SINGLE_STEP != 0
                {
                    machine.ctx.jump_target = resume;
                    machine.ctx.resume_delay = true;
                    pc = delay_pc;
                    None
                } else {
                    let delay_idx = (idx + 1) & (IMEM_WORDS - 1);
                    let (delay_instr, ref delay_timing) = ops[delay_idx];
                    pc = resume;
                    run_delay(
                        machine,
                        Some((delay_instr, delay_timing)),
                        delay_pc,
                        resume,
                        RspDpEndStep::new(step_base.saturating_add(steps)),
                    )
                }
            }
            Instr::Jump { target } => {
                let resume = target as u32;
                let delay_pc = next_pc(pc);
                if single_step_budget
                    && machine.sp_status() & fn64_runtime::SP_STATUS_SINGLE_STEP != 0
                {
                    machine.ctx.jump_target = resume;
                    machine.ctx.resume_delay = true;
                    pc = delay_pc;
                    None
                } else {
                    let delay_idx = (idx + 1) & (IMEM_WORDS - 1);
                    let (delay_instr, ref delay_timing) = ops[delay_idx];
                    pc = resume;
                    run_delay(
                        machine,
                        Some((delay_instr, delay_timing)),
                        delay_pc,
                        resume,
                        RspDpEndStep::new(step_base.saturating_add(steps)),
                    )
                }
            }
            Instr::Jal { target, ret } => {
                machine.set_reg(31, ret as u32);
                let resume = target as u32;
                let delay_pc = next_pc(pc);
                if single_step_budget
                    && machine.sp_status() & fn64_runtime::SP_STATUS_SINGLE_STEP != 0
                {
                    machine.ctx.jump_target = resume;
                    machine.ctx.resume_delay = true;
                    pc = delay_pc;
                    None
                } else {
                    let delay_idx = (idx + 1) & (IMEM_WORDS - 1);
                    let (delay_instr, ref delay_timing) = ops[delay_idx];
                    pc = resume;
                    run_delay(
                        machine,
                        Some((delay_instr, delay_timing)),
                        delay_pc,
                        resume,
                        RspDpEndStep::new(step_base.saturating_add(steps)),
                    )
                }
            }
            Instr::Jr { rs } => {
                let resume = canonical_rsp_pc(machine.reg(rs));
                let delay_pc = next_pc(pc);
                if single_step_budget
                    && machine.sp_status() & fn64_runtime::SP_STATUS_SINGLE_STEP != 0
                {
                    machine.ctx.jump_target = resume;
                    machine.ctx.resume_delay = true;
                    pc = delay_pc;
                    None
                } else {
                    let delay_idx = (idx + 1) & (IMEM_WORDS - 1);
                    let (delay_instr, ref delay_timing) = ops[delay_idx];
                    pc = resume;
                    run_delay(
                        machine,
                        Some((delay_instr, delay_timing)),
                        delay_pc,
                        resume,
                        RspDpEndStep::new(step_base.saturating_add(steps)),
                    )
                }
            }
            Instr::Jalr { rd, rs, ret } => {
                let resume = canonical_rsp_pc(machine.reg(rs));
                machine.set_reg(rd, ret as u32);
                let delay_pc = next_pc(pc);
                if single_step_budget
                    && machine.sp_status() & fn64_runtime::SP_STATUS_SINGLE_STEP != 0
                {
                    machine.ctx.jump_target = resume;
                    machine.ctx.resume_delay = true;
                    pc = delay_pc;
                    None
                } else {
                    let delay_idx = (idx + 1) & (IMEM_WORDS - 1);
                    let (delay_instr, ref delay_timing) = ops[delay_idx];
                    pc = resume;
                    run_delay(
                        machine,
                        Some((delay_instr, delay_timing)),
                        delay_pc,
                        resume,
                        RspDpEndStep::new(step_base.saturating_add(steps)),
                    )
                }
            }
            Instr::Unknown { word } => Some(trap_unknown(pc, word)),
        };

        if let Some(reason) = reason {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return InterpreterResult {
                reason,
                pc,
                steps,
                rsp_cycles: machine.pipeline.cycles() - cycle_base,
            };
        }
    }
}

/// Execute one complete 4 KiB IMEM image from `pc` until an architectural
/// exit or the deterministic instruction budget is exhausted.
pub fn run_imem(
    words: &[u32],
    pc: u32,
    machine: &mut RspMachine<'_>,
    step_budget: u64,
) -> InterpreterResult {
    assert!(
        !words.is_empty() && words.len() <= 0x400,
        "RSP IMEM image must contain 1..=1024 words"
    );
    let decoded = predecode_imem(words);
    // One-shot callers time each executed instruction rather than the whole
    // image: rspboot runs a handful of steps per call.
    let timing_at = |idx: usize| decoded.get(idx).map(OpTiming::of);
    run_predecoded_imem(words, &decoded, timing_at, pc, machine, step_budget)
}

fn run_predecoded_imem<T: std::borrow::Borrow<OpTiming>>(
    words: &[u32],
    decoded: &[Instr],
    timing_at: impl Fn(usize) -> Option<T>,
    pc: u32,
    machine: &mut RspMachine<'_>,
    step_budget: u64,
) -> InterpreterResult {
    assert!(
        !words.is_empty() && words.len() <= 0x400,
        "RSP IMEM image must contain 1..=1024 words"
    );
    assert_eq!(
        words.len(),
        decoded.len(),
        "predecoded IMEM table length must match word slice length"
    );
    assert!(step_budget > 0, "RSP interpreter budget must be nonzero");

    let mut pc = if machine.ctx.resume_address != 0 {
        let resume = canonical_rsp_pc(machine.ctx.resume_address);
        machine.ctx.resume_address = 0;
        resume
    } else {
        canonical_rsp_pc(pc)
    };
    let step_base = machine.ctx.steps;
    let cycle_base = machine.pipeline.cycles();
    let mut steps = 0u64;
    let trace = match (
        crate::rsp::recomp::content_safe_diagnostics(),
        rsp_execution_trace(),
    ) {
        (
            false,
            RspExecutionTrace::Enabled {
                instruction_limit,
                gprs,
            },
        ) => Some((*instruction_limit, gprs.as_ref())),
        _ => None,
    };

    loop {
        if steps == step_budget {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return InterpreterResult {
                reason: RspExitReason::StepLimit,
                pc,
                steps,
                rsp_cycles: machine.pipeline.cycles() - cycle_base,
            };
        }
        let idx = ((pc & 0x0fff) / 4) as usize;
        let Some(&word) = words.get(idx) else {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return InterpreterResult {
                reason: trap_imem_overrun(pc),
                pc,
                steps,
                rsp_cycles: machine.pipeline.cycles() - cycle_base,
            };
        };
        steps += 1;
        let delay_idx = if idx + 1 < words.len() {
            Some(idx + 1)
        } else if words.len() == IMEM_WORDS {
            // Hardware 12-bit IMEM PC wraps from 0x1ffc to 0x1000 for the delay slot.
            Some(0)
        } else {
            None
        };
        let delay_pc = next_pc(pc);
        // In-bounds: `words.get(idx)` succeeded above and
        // `decoded.len() == words.len()`.
        let instr = decoded[idx];
        // Only control transfers look at the delay slot.
        let delay = || delay_idx.and_then(|i| decoded.get(i).copied().zip(timing_at(i)));
        debug_assert_eq!(instr, decode(word, pc));
        debug_assert_eq!(
            delay().map(|(instr, _)| instr),
            delay_idx.map(|i| decode(words[i], delay_pc))
        );
        if let Some((trace_limit, trace_gprs)) = trace {
            let sequence = EXEC_TRACE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            if sequence < trace_limit {
                eprintln!(
                    "[fn64-rsp-exec] seq={} step={steps} pc={pc:#06x} word={word:#010x} \
                     delay={:#010x} instr={instr:?}",
                    sequence + 1,
                    delay_idx.map_or(0, |i| words[i]),
                );
                if !trace_gprs.is_empty() {
                    let values = trace_gprs
                        .iter()
                        .map(|&register| (register, machine.reg(register)))
                        .collect::<Vec<_>>();
                    eprintln!("[fn64-rsp-gpr] {values:08x?}");
                }
            }
        }
        let timing = timing_at(idx).expect("in-bounds: `decoded[idx]` exists");
        let step = RspDpEndStep::new(step_base.saturating_add(steps));
        if std::mem::take(&mut machine.ctx.resume_delay) {
            let target = machine.ctx.jump_target;
            let reason = run_delay(machine, Some((instr, timing)), pc, target, step);
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return InterpreterResult {
                reason: reason.unwrap_or(RspExitReason::StepLimit),
                pc: target,
                steps,
                rsp_cycles: machine.pipeline.cycles() - cycle_base,
            };
        }
        let finish_branch = |machine: &mut RspMachine<'_>, target, pc: &mut u32| {
            // An ordinary interpreter budget counts a branch and delay slot
            // together. A raw SP single step stops between the two issues.
            if step_budget == 1 && machine.sp_status() & fn64_runtime::SP_STATUS_SINGLE_STEP != 0 {
                machine.ctx.jump_target = target;
                machine.ctx.resume_delay = true;
                *pc = delay_pc;
                None
            } else {
                *pc = target;
                run_delay(machine, delay(), delay_pc, target, step)
            }
        };
        machine.issue_instruction(timing.borrow(), pc, Slot::Sequential);
        let reason = match instr {
            Instr::Break => {
                machine.break_rsp();
                pc = next_pc(pc);
                Some(RspExitReason::Broke)
            }
            Instr::Nop => {
                pc = next_pc(pc);
                None
            }
            Instr::Lui { rt, imm } => {
                machine.set_reg(rt, (imm as u32) << 16);
                pc = next_pc(pc);
                None
            }
            Instr::AluImm { op, rt, rs, imm } => {
                exec_alu_imm(machine, op, rt, rs, imm);
                pc = next_pc(pc);
                None
            }
            Instr::AluReg { op, rd, rs, rt } => {
                exec_alu_reg(machine, op, rd, rs, rt);
                pc = next_pc(pc);
                None
            }
            Instr::Shift { op, rd, rt, sa } => {
                exec_shift(machine, op, rd, rt, sa as u32, None);
                pc = next_pc(pc);
                None
            }
            Instr::ShiftVar { op, rd, rt, rs } => {
                exec_shift(machine, op, rd, rt, 0, Some(rs));
                pc = next_pc(pc);
                None
            }
            Instr::Load { op, rt, base, off } => {
                exec_load(machine, op, rt, base, off);
                pc = next_pc(pc);
                None
            }
            Instr::Store { op, rt, base, off } => {
                exec_store(machine, op, rt, base, off);
                pc = next_pc(pc);
                None
            }
            Instr::Mfc0 { rt, cop0 } => {
                let value = machine.read_cp0(cop0);
                machine.set_reg(rt, value);
                pc = next_pc(pc);
                None
            }
            Instr::Mtc0 { rt, cop0 } => {
                let value = machine.reg(rt);
                if cop0 == 4 {
                    machine.record_signal_write(value);
                }
                let reason = machine.write_cp0_at_step(
                    cop0,
                    value,
                    RspDpEndStep::new(step_base.saturating_add(steps)),
                );
                if waits_for_host(reason) {
                    machine.ctx.resume_address = next_pc(pc);
                } else {
                    pc = next_pc(pc);
                }
                reason
            }
            Instr::Mfc2 { rt, vs, elem } => {
                let value = machine.mfc2(vs, elem);
                machine.set_reg(rt, value);
                pc = next_pc(pc);
                None
            }
            Instr::Mtc2 { rt, vs, elem } => {
                let value = machine.reg(rt);
                machine.mtc2(vs, elem, value);
                pc = next_pc(pc);
                None
            }
            Instr::Cfc2 { rt, cd } => {
                let value = machine.cfc2(cd);
                machine.set_reg(rt, value);
                pc = next_pc(pc);
                None
            }
            Instr::Ctc2 { rt, cd } => {
                let value = machine.reg(rt);
                machine.ctc2(cd, value);
                pc = next_pc(pc);
                None
            }
            Instr::VLoad {
                op,
                vt,
                elem,
                base,
                off,
            } => {
                let value = machine.reg(base);
                machine.vload(op, vt, elem, value, off);
                pc = next_pc(pc);
                None
            }
            Instr::VStore {
                op,
                vt,
                elem,
                base,
                off,
            } => {
                let value = machine.reg(base);
                machine.vstore(op, vt, elem, value, off);
                pc = next_pc(pc);
                None
            }
            Instr::Vu {
                op,
                vd,
                vs,
                vt,
                e,
                de,
            } => {
                let invocation = OpInvocation {
                    vd: vd as usize,
                    vs: vs as usize,
                    vt: vt as usize,
                    e: e as usize,
                    de: de as usize,
                    vs_index: vs as usize,
                };
                match dispatch(machine.vu(), op, invocation) {
                    OpStatus::Executed => {
                        pc = next_pc(pc);
                        None
                    }
                    OpStatus::Unimplemented(op) => Some(trap_unknown_vu(pc, op)),
                }
            }
            Instr::Branch { op, rs, rt, target } => {
                let taken = match op {
                    BranchOp::Beq => machine.reg(rs) == machine.reg(rt),
                    BranchOp::Bne => machine.reg(rs) != machine.reg(rt),
                };
                let resume = if taken {
                    target as u32
                } else {
                    canonical_rsp_pc(pc.wrapping_add(8))
                };
                if fn64_runtime::rcp_trace::active() {
                    fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Branch {
                        pc,
                        taken,
                        resume,
                        cycle: machine.pipeline.cycles(),
                    });
                }
                finish_branch(machine, resume, &mut pc)
            }
            Instr::BranchZ {
                op,
                rs,
                target,
                link,
            } => {
                let value = machine.reg(rs) as i32;
                let taken = match op {
                    BranchZOp::Blez => value <= 0,
                    BranchZOp::Bgtz => value > 0,
                    BranchZOp::Bltz => value < 0,
                    BranchZOp::Bgez => value >= 0,
                };
                if let Some(ret) = link {
                    machine.set_reg(31, ret as u32);
                }
                let resume = if taken {
                    target as u32
                } else {
                    canonical_rsp_pc(pc.wrapping_add(8))
                };
                if fn64_runtime::rcp_trace::active() {
                    fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Branch {
                        pc,
                        taken,
                        resume,
                        cycle: machine.pipeline.cycles(),
                    });
                }
                finish_branch(machine, resume, &mut pc)
            }
            Instr::Jump { target } => {
                let resume = target as u32;
                finish_branch(machine, resume, &mut pc)
            }
            Instr::Jal { target, ret } => {
                machine.set_reg(31, ret as u32);
                let resume = target as u32;
                finish_branch(machine, resume, &mut pc)
            }
            Instr::Jr { rs } => {
                let resume = canonical_rsp_pc(machine.reg(rs));
                finish_branch(machine, resume, &mut pc)
            }
            Instr::Jalr { rd, rs, ret } => {
                let resume = canonical_rsp_pc(machine.reg(rs));
                machine.set_reg(rd, ret as u32);
                finish_branch(machine, resume, &mut pc)
            }
            Instr::Unknown { word } => Some(trap_unknown(pc, word)),
        };

        if let Some(reason) = reason {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return InterpreterResult {
                reason,
                pc,
                steps,
                rsp_cycles: machine.pipeline.cycles() - cycle_base,
            };
        }
    }
}

/// Decode one complete IMEM image into a table with one [`Instr`] per word:
/// entry `i` holds `decode(words[i], 0x1000 + 4 * i as u32)` — exactly the
/// `(word, pc)` pair the step loop passed to `decode` when it decoded per
/// step, because [`run_imem`] normalizes every pc into the 0x1000..=0x1ffc
/// window before decoding (entry pc, `next_pc`, decoded branch/jump targets,
/// and the `Jr`/`Jalr` masking all preserve it).
///
/// INVARIANT this relies on: `decode(word, pc)` is a pure function of
/// `(word, pc & 0x0fff)` — pc feeds only `branch_target()` and
/// `link_address()`, both of which mask through `& 0x0FFF` after an add.
/// Pinned by the pc-window lemma test in
/// `tests/rsp_predecode_equivalence.rs`; the `debug_assert_eq!` pair in the
/// step loop re-checks full equivalence on every debug-build run.
///
/// `pub` (rather than `pub(crate)`) solely so the integration-test crate can
/// exercise table/per-step equivalence directly; it is also the seam where a
/// digest-keyed cross-call cache would slot in if a measurement ever
/// justifies one.
pub fn predecode_imem(words: &[u32]) -> Vec<Instr> {
    words
        .iter()
        .enumerate()
        .map(|(i, &word)| decode(word, 0x1000 + (i as u32) * 4))
        .collect()
}

/// N64 RSP hardware `SP_PC` is a 10-bit word index into 4 KiB IMEM, so bits
/// `0..1` are ignored on loads, `JR`/`JALR` targets, and sequential wrap.
#[inline]
const fn canonical_rsp_pc(pc: u32) -> u32 {
    0x1000 | (pc & 0x0ffc)
}

fn next_pc(pc: u32) -> u32 {
    canonical_rsp_pc(pc.wrapping_add(4))
}

/// Whether an MTC0 left the program waiting for a host step (an IMEM DMA) that
/// resumes at `resume_address`. A halted RSP has really stopped: SP_PC says
/// where, and the CPU may move it.
fn waits_for_host(reason: Option<RspExitReason>) -> bool {
    !matches!(reason, None | Some(RspExitReason::Halted))
}

#[inline(always)]
fn run_delay(
    machine: &mut RspMachine<'_>,
    delay: Option<(Instr, impl std::borrow::Borrow<OpTiming>)>,
    delay_pc: u32,
    resume_pc: u32,
    step: RspDpEndStep,
) -> Option<RspExitReason> {
    let delay = delay.map(|(instr, timing)| {
        let taken = resume_pc != next_pc(delay_pc);
        machine.issue_instruction(timing.borrow(), delay_pc, Slot::Delay { taken });
        instr
    });
    match delay {
        None | Some(Instr::Nop) => None,
        Some(Instr::AluImm { op, rt, rs, imm }) => {
            exec_alu_imm(machine, op, rt, rs, imm);
            None
        }
        Some(Instr::AluReg { op, rd, rs, rt }) => {
            exec_alu_reg(machine, op, rd, rs, rt);
            None
        }
        Some(Instr::Shift { op, rd, rt, sa }) => {
            exec_shift(machine, op, rd, rt, sa as u32, None);
            None
        }
        Some(Instr::ShiftVar { op, rd, rt, rs }) => {
            exec_shift(machine, op, rd, rt, 0, Some(rs));
            None
        }
        Some(Instr::Lui { rt, imm }) => {
            machine.set_reg(rt, (imm as u32) << 16);
            None
        }
        Some(Instr::Load { op, rt, base, off }) => {
            exec_load(machine, op, rt, base, off);
            None
        }
        Some(Instr::Store { op, rt, base, off }) => {
            exec_store(machine, op, rt, base, off);
            None
        }
        Some(Instr::Mfc0 { rt, cop0 }) => {
            let value = machine.read_cp0(cop0);
            machine.set_reg(rt, value);
            None
        }
        Some(Instr::Mtc0 { rt, cop0 }) => {
            let value = machine.reg(rt);
            if cop0 == 4 {
                machine.record_signal_write(value);
            }
            let reason = machine.write_cp0_at_step(cop0, value, step);
            if waits_for_host(reason) {
                machine.ctx.resume_address = resume_pc;
            }
            reason
        }
        Some(Instr::Mfc2 { rt, vs, elem }) => {
            let value = machine.mfc2(vs, elem);
            machine.set_reg(rt, value);
            None
        }
        Some(Instr::Mtc2 { rt, vs, elem }) => {
            let value = machine.reg(rt);
            machine.mtc2(vs, elem, value);
            None
        }
        Some(Instr::Cfc2 { rt, cd }) => {
            let value = machine.cfc2(cd);
            machine.set_reg(rt, value);
            None
        }
        Some(Instr::Ctc2 { rt, cd }) => {
            let value = machine.reg(rt);
            machine.ctc2(cd, value);
            None
        }
        Some(Instr::VLoad {
            op,
            vt,
            elem,
            base,
            off,
        }) => {
            let value = machine.reg(base);
            machine.vload(op, vt, elem, value, off);
            None
        }
        Some(Instr::VStore {
            op,
            vt,
            elem,
            base,
            off,
        }) => {
            let value = machine.reg(base);
            machine.vstore(op, vt, elem, value, off);
            None
        }
        Some(Instr::Vu {
            op,
            vd,
            vs,
            vt,
            e,
            de,
        }) => {
            let invocation = OpInvocation {
                vd: vd as usize,
                vs: vs as usize,
                vt: vt as usize,
                e: e as usize,
                de: de as usize,
                vs_index: vs as usize,
            };
            match dispatch(machine.vu(), op, invocation) {
                OpStatus::Executed => None,
                OpStatus::Unimplemented(op) => Some(trap_unknown_vu(delay_pc, op)),
            }
        }
        Some(Instr::Break) => {
            machine.break_rsp();
            Some(RspExitReason::Broke)
        }
        Some(Instr::Unknown { word }) => Some(trap_unknown(delay_pc, word)),
        Some(
            illegal @ (Instr::Branch { .. }
            | Instr::BranchZ { .. }
            | Instr::Jump { .. }
            | Instr::Jal { .. }
            | Instr::Jr { .. }
            | Instr::Jalr { .. }),
        ) => trap_delay_slot_control(delay_pc, illegal),
    }
}

fn exec_alu_imm(machine: &mut RspMachine<'_>, op: AluImmOp, rt: u8, rs: u8, imm: u16) {
    let signed = imm as i16 as i32 as u32;
    let value = match op {
        AluImmOp::Addi | AluImmOp::Addiu => machine.reg(rs).wrapping_add(signed),
        AluImmOp::Andi => machine.reg(rs) & imm as u32,
        AluImmOp::Ori => machine.reg(rs) | imm as u32,
        AluImmOp::Xori => machine.reg(rs) ^ imm as u32,
        AluImmOp::Slti => ((machine.reg(rs) as i32) < imm as i16 as i32) as u32,
        AluImmOp::Sltiu => (machine.reg(rs) < signed) as u32,
    };
    machine.set_reg(rt, value);
}

fn exec_alu_reg(machine: &mut RspMachine<'_>, op: AluRegOp, rd: u8, rs: u8, rt: u8) {
    let value = match op {
        AluRegOp::Add | AluRegOp::Addu => machine.reg(rs).wrapping_add(machine.reg(rt)),
        AluRegOp::Sub | AluRegOp::Subu => machine.reg(rs).wrapping_sub(machine.reg(rt)),
        AluRegOp::And => machine.reg(rs) & machine.reg(rt),
        AluRegOp::Or => machine.reg(rs) | machine.reg(rt),
        AluRegOp::Xor => machine.reg(rs) ^ machine.reg(rt),
        AluRegOp::Nor => !(machine.reg(rs) | machine.reg(rt)),
        AluRegOp::Slt => ((machine.reg(rs) as i32) < (machine.reg(rt) as i32)) as u32,
        AluRegOp::Sltu => (machine.reg(rs) < machine.reg(rt)) as u32,
    };
    machine.set_reg(rd, value);
}

fn exec_shift(
    machine: &mut RspMachine<'_>,
    op: ShiftOp,
    rd: u8,
    rt: u8,
    immediate: u32,
    variable: Option<u8>,
) {
    let amount = variable.map_or(immediate, |reg| machine.reg(reg) & 31);
    let value = match op {
        ShiftOp::Sll => machine.reg(rt) << amount,
        ShiftOp::Srl => machine.reg(rt) >> amount,
        ShiftOp::Sra => ((machine.reg(rt) as i32) >> amount) as u32,
    };
    machine.set_reg(rd, value);
}

fn exec_load(machine: &mut RspMachine<'_>, op: LoadOp, rt: u8, base: u8, off: i16) {
    let addr = machine.reg(base).wrapping_add(off as i32 as u32);
    let value = match op {
        LoadOp::Lb => machine.load_b(addr),
        LoadOp::Lbu => machine.load_bu(addr),
        LoadOp::Lh => machine.load_h(addr),
        LoadOp::Lhu => machine.load_hu(addr),
        LoadOp::Lw => machine.load_w(addr),
    };
    machine.set_reg(rt, value);
}

fn exec_store(machine: &mut RspMachine<'_>, op: StoreOp, rt: u8, base: u8, off: i16) {
    let addr = machine.reg(base).wrapping_add(off as i32 as u32);
    let value = machine.reg(rt);
    match op {
        StoreOp::Sb => machine.store_b(addr, value),
        StoreOp::Sh => machine.store_h(addr, value),
        StoreOp::Sw => machine.store_w(addr, value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_execution_trace_ignores_dependent_configuration() {
        assert_eq!(
            parse_rsp_execution_trace(false, Some("not-an-integer"), Some("99,wat")),
            RspExecutionTrace::Disabled
        );
    }

    #[test]
    fn enabled_execution_trace_parses_limit_and_registers_once() {
        assert_eq!(
            parse_rsp_execution_trace(true, Some("17"), Some("1, 8,31")),
            RspExecutionTrace::Enabled {
                instruction_limit: 17,
                gprs: Box::from([1, 8, 31]),
            }
        );
    }

    #[test]
    #[should_panic(expected = "RSP_TRACE_EXEC_GPRS register index must be below 32")]
    fn enabled_execution_trace_rejects_out_of_range_registers() {
        let _ = parse_rsp_execution_trace(true, None, Some("32"));
    }

    #[test]
    fn executes_scalar_delay_slot_and_break_from_arbitrary_pc() {
        let mut words = vec![0u32; 0x400];
        // addiu r2,r0,1; beq r0,r0,+1; addiu r2,r2,2; break
        words[0x20] = (0x09 << 26) | (2 << 16) | 1;
        words[0x21] = (0x04 << 26) | 1;
        words[0x22] = (0x09 << 26) | (2 << 21) | (2 << 16) | 2;
        words[0x23] = 0x0000_000d;
        let mut rdram = vec![0u8; 0x100];
        let mut machine = RspMachine::new(&mut rdram);

        let result = run_imem(&words, 0x80, &mut machine, 20);
        assert_eq!(result.reason, RspExitReason::Broke);
        assert_eq!(machine.reg(2), 3);
        assert_eq!(result.steps, 3);
    }

    #[test]
    fn budget_exit_preserves_pc_for_deterministic_resume() {
        let words = vec![0u32; 0x400];
        let mut rdram = vec![0u8; 0x100];
        let mut machine = RspMachine::new(&mut rdram);
        let result = run_imem(&words, 0, &mut machine, 3);
        assert_eq!(result.reason, RspExitReason::StepLimit);
        assert_eq!(result.pc, 0x100c);
        assert_eq!(result.steps, 3);
    }

    #[test]
    fn unaligned_entry_pc_resume_address_and_jr_jalr_mask_low_two_bits() {
        let mut words = vec![0u32; IMEM_WORDS];
        let addiu = |rt: u32, imm: u16| (0x09 << 26) | (rt << 16) | u32::from(imm);
        let jr = |rs: u32| (rs << 21) | 0x08;
        let jalr = |rd: u32, rs: u32| (rs << 21) | (rd << 11) | 0x09;
        // 0x1000: addiu r2, r0, 0x101e (unaligned target -> masks to 0x101c)
        // 0x1004: jr r2
        // 0x1008: addiu r3, r0, 1 (delay slot)
        // 0x101c: addiu r4, r0, 0x102e (unaligned target -> masks to 0x102c)
        // 0x1020: jalr r5, r4 (r5 = 0x028)
        // 0x1024: addiu r6, r0, 2 (delay slot)
        // 0x102c: addiu r7, r0, 3
        // 0x1030: break
        words[0] = addiu(2, 0x101e);
        words[1] = jr(2);
        words[2] = addiu(3, 1);
        words[7] = addiu(4, 0x102e);
        words[8] = jalr(5, 4);
        words[9] = addiu(6, 2);
        words[11] = addiu(7, 3);
        words[12] = 0x0000_000d;

        let mut rdram = vec![0u8; 0x100];
        let mut machine = RspMachine::new(&mut rdram);

        // Start from unaligned PC 0x1002 (masks to 0x1000) and stop right after JR.
        let first = run_imem(&words, 0x1002, &mut machine, 2);
        assert_eq!(first.reason, RspExitReason::StepLimit);
        assert_eq!(first.pc, 0x101c);
        assert_eq!(machine.reg(3), 1);

        // Resuming from the returned PC (and passing through unaligned JALR) completes.
        let second = run_imem(&words, first.pc, &mut machine, 10);
        assert_eq!(second.reason, RspExitReason::Broke);
        assert_eq!(second.pc, 0x1034);
        assert_eq!(machine.reg(5), 0x028);
        assert_eq!(machine.reg(6), 2);
        assert_eq!(machine.reg(7), 3);

        // Unaligned resume_address and 0x1ffe entry both mask to 0x1ffc.
        words[1023] = 0x0000_000d; // 0x1ffc: break
        machine.ctx.resume_address = 0x1ffe;
        let resumed = run_imem(&words, 0, &mut machine, 4);
        assert_eq!(resumed.reason, RspExitReason::Broke);
        assert_eq!(resumed.pc, 0x1000);

        let direct = run_imem(&words, 0x1ffe, &mut machine, 4);
        assert_eq!(direct.reason, RspExitReason::Broke);
        assert_eq!(direct.pc, 0x1000);
    }

    #[test]
    fn untaken_branch_at_imem_tail_wraps_pc_into_canonical_window() {
        let mut words = vec![0u32; IMEM_WORDS];
        // 0x1ff8: bne r0, r0, +1 (never taken; fall-through wraps 0x2000 -> 0x1000)
        words[1022] = (0x05 << 26) | 1;
        words[1023] = 0; // nop delay slot
        words[0] = 0x0000_000d; // break
        let mut rdram = vec![0u8; 0x100];
        let mut machine = RspMachine::new(&mut rdram);

        let first = run_imem(&words, 0x1ff8, &mut machine, 1);
        assert_eq!(first.reason, RspExitReason::StepLimit);
        assert_eq!(first.pc, 0x1000);
        let second = run_imem(&words, first.pc, &mut machine, 2);
        assert_eq!(second.reason, RspExitReason::Broke);
        assert_eq!(second.pc, 0x1004);
    }

    #[test]
    fn break_leaves_the_pc_on_the_next_instruction_to_run() {
        const BREAK: u32 = 0x0000_000d;
        let run = |program: &[(usize, u32)], entry: u32| {
            let mut words = vec![0u32; IMEM_WORDS];
            for &(index, word) in program {
                words[index] = word;
            }
            let mut rdram = vec![0u8; 0x100];
            let mut machine = RspMachine::new(&mut rdram);
            let result = run_imem(&words, entry, &mut machine, 8);
            assert_eq!(result.reason, RspExitReason::Broke);
            result.pc
        };
        assert_eq!(run(&[(1, BREAK)], 0), 0x1008);
        assert_eq!(run(&[(1023, BREAK)], 0xffc), 0x1000);
        let (beq, bne) = ((0x04 << 26) | 6, (0x05 << 26) | 6);
        assert_eq!(run(&[(0, beq), (1, BREAK)], 0), 0x101c);
        assert_eq!(run(&[(0, bne), (1, BREAK)], 0), 0x1008);
    }

    #[test]
    fn setting_halt_through_mtc0_stops_before_the_next_instruction() {
        const SET_HALT: u32 = 0x3401_0002; // ori r1, r0, SP_SET_HALT
        const CLR_AND_SET_HALT: u32 = 0x3401_0003;
        const STATUS: u32 = 0x4081_2000; // mtc0 r1, c4
        const MARK: u32 = 0x3402_005a; // ori r2, r0, 0x5a
        const BREAK: u32 = 0x0000_000d;
        const J_0X20: u32 = (0x02 << 26) | 8;
        let run = |program: &[u32]| {
            let mut words = program.to_vec();
            words.resize(IMEM_WORDS, 0);
            words[12] = BREAK;
            let mut rdram = vec![0u8; 0x100];
            let mut machine = RspMachine::new(&mut rdram);
            let result = run_imem(&words, 0, &mut machine, 32);
            (
                result.pc,
                result.steps,
                machine.sp_status(),
                machine.reg(2),
                machine.ctx.resume_address,
            )
        };
        assert_eq!(run(&[SET_HALT, STATUS, MARK]), (0x1008, 2, 1, 0, 0));
        assert_eq!(run(&[SET_HALT, J_0X20, STATUS, MARK]), (0x1020, 2, 1, 0, 0));
        assert_eq!(
            run(&[CLR_AND_SET_HALT, STATUS, MARK]),
            (0x1034, 13, 3, 0x5a, 0)
        );
    }

    #[test]
    #[should_panic(expected = "RSP interpreter budget must be nonzero")]
    fn zero_step_budget_remains_rejected() {
        let words = vec![0x0000_000du32; 4];
        let mut rdram = vec![0u8; 0x100];
        let mut machine = RspMachine::new(&mut rdram);
        let _ = run_imem(&words, 0, &mut machine, 0);
    }

    #[test]
    fn dpc_submission_retains_the_exact_interpreter_dp_end_step() {
        let addiu = |rt: u32, imm: u16| (0x09 << 26) | (rt << 16) | u32::from(imm);
        let mtc0 = |rt: u32, cop0: u32| (0x10 << 26) | (0x04 << 21) | (rt << 16) | (cop0 << 11);
        let words = [
            addiu(2, 0x20),
            mtc0(2, 8),
            addiu(2, 0x40),
            mtc0(2, 9),
            0x0000_000d,
        ];
        let mut rdram = vec![0u8; 0x100];
        let mut machine = RspMachine::new(&mut rdram);
        machine.ctx.steps = 7;

        let result = run_imem(&words, 0, &mut machine, 20);

        assert_eq!(result.reason, RspExitReason::Broke);
        assert_eq!(result.steps, 5);
        assert_eq!(machine.ctx.steps, 12);
        let submissions = machine.take_dp_submissions();
        assert_eq!(submissions.len(), 1);
        assert_eq!(submissions[0].dp_end_step(), Some(RspDpEndStep::new(11)));
    }

    fn encode_imem_bytes(words: &[u32]) -> [u8; IMEM_BYTES] {
        let mut imem = [0u8; IMEM_BYTES];
        for (idx, &word) in words.iter().take(IMEM_WORDS).enumerate() {
            imem[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        imem
    }

    #[test]
    fn cached_imem_program_matches_run_imem_bit_identically() {
        let mut words = vec![0u32; IMEM_WORDS];
        // addiu r2,r0,1; addiu r3,r0,10; loop: addiu r2,r2,3; bne r3,r0,-2; addiu r3,r3,-1; break
        words[0x10] = (0x09 << 26) | (2 << 16) | 1;
        words[0x11] = (0x09 << 26) | (3 << 16) | 10;
        words[0x12] = (0x09 << 26) | (2 << 21) | (2 << 16) | 3;
        words[0x13] = (0x05 << 26) | (3 << 21) | u32::from((-2i16) as u16);
        words[0x14] = (0x09 << 26) | (3 << 21) | (3 << 16) | u32::from((-1i16) as u16);
        words[0x15] = 0x0000_000d;

        let imem = encode_imem_bytes(&words);
        let program = CachedImemProgram::from_be_bytes(&imem);
        assert_eq!(program.word_count(), IMEM_WORDS);

        let mut rdram_a = vec![0u8; 0x100];
        let mut rdram_b = vec![0u8; 0x100];
        let mut machine_a = RspMachine::new(&mut rdram_a);
        let mut machine_b = RspMachine::new(&mut rdram_b);

        let res_uncached = run_imem(&words, 0x40, &mut machine_a, 100);
        let res_cached = run_cached_imem(&program, 0x40, &mut machine_b, 100);

        assert_eq!(res_cached, res_uncached);
        assert_eq!(res_cached.reason, RspExitReason::Broke);
        for reg in 0..32 {
            assert_eq!(machine_b.reg(reg), machine_a.reg(reg));
        }
    }

    #[test]
    fn imem_program_cache_hits_exact_image_misses_on_single_byte_change_and_caps_mru() {
        let mut cache = ImemProgramCache::new();
        assert!(cache.is_empty());

        let mut img_a = [0u8; IMEM_BYTES];
        img_a[0..4].copy_from_slice(&0x0000_000du32.to_be_bytes());

        let p1 = cache.get_or_compile(&img_a);
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 0);
        assert_eq!(cache.len(), 1);

        let p2 = cache.get_or_compile(&img_a);
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 1);
        assert!(std::sync::Arc::ptr_eq(&p1, &p2));

        // 1-byte mutation must miss and return a distinct program.
        let mut img_b = img_a;
        img_b[IMEM_BYTES - 1] ^= 0x01;
        let p3 = cache.get_or_compile(&img_b);
        assert_eq!(cache.misses(), 2);
        assert_eq!(cache.hits(), 1);
        assert!(!std::sync::Arc::ptr_eq(&p1, &p3));

        // Filling beyond MAX_ENTRIES evicts LRU without exceeding cap.
        for i in 0..(ImemProgramCache::MAX_ENTRIES + 8) as u8 {
            let mut img = [0u8; IMEM_BYTES];
            img[16] = i;
            let _ = cache.get_or_compile(&img);
        }
        assert_eq!(cache.len(), ImemProgramCache::MAX_ENTRIES);
    }

    #[test]
    fn branch_at_imem_end_executes_wrapped_delay_slot_at_0x1000() {
        let mut words = vec![0u32; IMEM_WORDS];
        // 0x1000 (delay slot for 0x1ffc): addiu r4, r4, 7
        words[0] = (0x09 << 26) | (4 << 21) | (4 << 16) | 7;
        // 0x1004 (fallthrough of not-taken branch at 0x1ffc): addiu r5, r0, 0x11; break
        words[1] = (0x09 << 26) | (5 << 16) | 0x11;
        words[2] = 0x0000_000d;
        // 0x1010 (taken target of branch at 0x1ffc, imm = +4 from 0x1000): addiu r5, r0, 0x22; break
        words[4] = (0x09 << 26) | (5 << 16) | 0x22;
        words[5] = 0x0000_000d;
        // 0x1ffc: beq r2, r0, +4 (target = (0x1ffc + 4 + 16) & 0x0ffc | 0x1000 = 0x1010)
        words[IMEM_WORDS - 1] = (0x04 << 26) | (2 << 21) | 4;

        let mut rdram = vec![0u8; 64];

        // Taken branch at 0x1ffc executes delay slot at 0x1000 and lands at 0x1010.
        {
            let mut taken = RspMachine::new(&mut rdram);
            taken.set_reg(2, 0);
            let res = run_imem(&words, 0x1ffc, &mut taken, 32);
            assert_eq!(res.reason, RspExitReason::Broke);
            assert_eq!(taken.reg(4), 7, "wrapped delay slot at 0x1000 must execute");
            assert_eq!(taken.reg(5), 0x22, "taken branch must land at 0x1010");
        }

        // Not-taken branch at 0x1ffc executes delay slot at 0x1000 and falls through to 0x1004.
        {
            let mut not_taken = RspMachine::new(&mut rdram);
            not_taken.set_reg(2, 1);
            let res = run_imem(&words, 0x1ffc, &mut not_taken, 32);
            assert_eq!(res.reason, RspExitReason::Broke);
            assert_eq!(
                not_taken.reg(4),
                7,
                "wrapped delay slot at 0x1000 must execute on fallthrough"
            );
            assert_eq!(
                not_taken.reg(5),
                0x11,
                "not-taken branch at 0x1ffc must wrap fallthrough to 0x1004"
            );
        }

        // Indirect jr at 0x1ffc also executes wrapped delay slot at 0x1000.
        words[IMEM_WORDS - 1] = (3 << 21) | 0x08; // jr r3
        {
            let mut indirect = RspMachine::new(&mut rdram);
            indirect.set_reg(3, 0x1012); // unaligned -> canonical 0x1010
            let res = run_imem(&words, 0x1ffe, &mut indirect, 32);
            assert_eq!(res.reason, RspExitReason::Broke);
            assert_eq!(indirect.reg(4), 7);
            assert_eq!(indirect.reg(5), 0x22);
        }
    }

    #[test]
    #[ignore = "manual release benchmark for cached IMEM LLE vs uncached run_imem"]
    fn bench_cached_imem_lle_vs_uncached_run_imem() {
        // Synthetic 1,000-step RSP loop chunked across 5,000 iterations to measure
        // per-chunk IMEM Vec<u32> allocation + predecode_imem overhead.
        let mut words = vec![0u32; IMEM_WORDS];
        // addiu r2,r0,100; loop: bne r2,r0,-1; addiu r2,r2,-1; break
        words[0] = (0x09 << 26) | (2 << 16) | 100;
        words[1] = (0x05 << 26) | (2 << 21) | u32::from((-1i16) as u16);
        words[2] = (0x09 << 26) | (2 << 21) | (2 << 16) | u32::from((-1i16) as u16);
        words[3] = 0x0000_000d;
        let imem = encode_imem_bytes(&words);

        let iterations = 5_000usize;
        let mut rdram = vec![0u8; 0x100];

        let t0 = std::time::Instant::now();
        for _ in 0..iterations {
            let mut machine = RspMachine::new(&mut rdram);
            let chunk_words: Vec<u32> = imem
                .chunks_exact(4)
                .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let res = run_imem(&chunk_words, 0, &mut machine, 1000);
            assert_eq!(res.reason, RspExitReason::Broke);
        }
        let uncached = t0.elapsed();

        let mut cache = ImemProgramCache::new();
        let t1 = std::time::Instant::now();
        for _ in 0..iterations {
            let mut machine = RspMachine::new(&mut rdram);
            let program = cache.get_or_compile(&imem);
            let res = run_cached_imem(&program, 0, &mut machine, 1000);
            assert_eq!(res.reason, RspExitReason::Broke);
        }
        let cached = t1.elapsed();

        let speedup = uncached.as_secs_f64() / cached.as_secs_f64().max(1e-9);
        eprintln!(
            "RSP LLE IMEM bench ({iterations} chunks): uncached={:.3} ms ({:.2} us/chunk), cached={:.3} ms ({:.2} us/chunk), speedup={speedup:.2}x (hits={}, misses={})",
            uncached.as_secs_f64() * 1000.0,
            uncached.as_secs_f64() * 1e6 / iterations as f64,
            cached.as_secs_f64() * 1000.0,
            cached.as_secs_f64() * 1e6 / iterations as f64,
            cache.hits(),
            cache.misses(),
        );
    }
}
