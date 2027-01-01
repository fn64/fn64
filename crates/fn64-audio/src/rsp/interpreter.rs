//! General clean-room RSP instruction interpreter.
//!
//! The decoder, scalar semantics, vector operations, and delay-slot rules are
//! the same typed components used by the Rust RSP recompiler. This runner is
//! the universal fallback for an IMEM generation that has no digest-selected
//! HLE or precompiled translation. Encodings and behavior come from the public
//! SGI *Nintendo 64 RSP Programmer's Guide* and MIT Rabbitizer tables; no GPL
//! runtime implementation was consulted.

#[cfg(test)]
mod bench;
mod counted_wait;
#[cfg(test)]
mod differential;
mod poll;
mod threaded;
pub use counted_wait::RspCountedWait;
pub use poll::{RspPoll, RspSliceWait};

use super::context::RspExitReason;
use super::decode::{
    decode, AluImmOp, AluRegOp, BranchOp, BranchZOp, Instr, LoadOp, ShiftOp, StoreOp, VLoadOp,
    VStoreOp,
};
use super::ops::{dispatch, OpInvocation, OpStatus, VuOp};
use super::pipeline::{FastOpTiming, OpTiming, PipeBlockMemo, RspPipeline, Slot};
use super::recomp::runtime::{RspDpEndStep, RspMachine};
use super::recomp::{trap_delay_slot_control, trap_imem_overrun, trap_unknown, trap_unknown_vu};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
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

/// Static SP_STATUS checkpoint classification for a single IMEM word.
/// Matches the raw-kick checkpoint rules (N64brew SP_STATUS): an `MFC0 rt, c4`
/// feeding a conditional branch to/past `BREAK` either yields to the host
/// (`Exit`) or delegates to the poll-stability loop (`Poll`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusCheckpoint {
    None,
    Poll,
    Exit,
}

/// Compact pre-decoded instruction for the hot interpreter loop.
/// Flattens the common immediate/branch/CP0 sub-variants and embeds static
/// status-checkpoint markers directly on `MFC0 c4` so non-checkpoint
/// instructions pay zero checkpoint overhead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastInstr {
    Nop,
    AluReg {
        op: AluRegOp,
        rd: u8,
        rs: u8,
        rt: u8,
    },
    Shift {
        op: ShiftOp,
        rd: u8,
        rt: u8,
        sa: u8,
    },
    ShiftVar {
        op: ShiftOp,
        rd: u8,
        rt: u8,
        rs: u8,
    },
    Addiu {
        rt: u8,
        rs: u8,
        imm: i16,
    },
    Andi {
        rt: u8,
        rs: u8,
        imm: u16,
    },
    Ori {
        rt: u8,
        rs: u8,
        imm: u16,
    },
    Xori {
        rt: u8,
        rs: u8,
        imm: u16,
    },
    Slti {
        rt: u8,
        rs: u8,
        imm: i16,
    },
    Sltiu {
        rt: u8,
        rs: u8,
        imm: i16,
    },
    Lui {
        rt: u8,
        imm: u16,
    },
    Load {
        op: LoadOp,
        rt: u8,
        base: u8,
        off: i16,
    },
    Store {
        op: StoreOp,
        rt: u8,
        base: u8,
        off: i16,
    },
    Beq {
        rs: u8,
        rt: u8,
        target: u16,
    },
    Bne {
        rs: u8,
        rt: u8,
        target: u16,
    },
    BranchZ {
        op: BranchZOp,
        rs: u8,
        target: u16,
        link: Option<u16>,
    },
    Jump {
        target: u16,
    },
    Jal {
        target: u16,
        ret: u16,
    },
    Jr {
        rs: u8,
    },
    Jalr {
        rd: u8,
        rs: u8,
        ret: u16,
    },
    Break,
    Mfc0Zero {
        rt: u8,
    },
    Mfc0 {
        rt: u8,
        cop0: u8,
    },
    Mfc0CheckpointExit {
        rt: u8,
    },
    Mfc0CheckpointPoll {
        rt: u8,
    },
    Mtc0 {
        rt: u8,
        cop0: u8,
    },
    Mfc2 {
        rt: u8,
        vs: u8,
        elem: u8,
    },
    Mtc2 {
        rt: u8,
        vs: u8,
        elem: u8,
    },
    Cfc2 {
        rt: u8,
        cd: u8,
    },
    Ctc2 {
        rt: u8,
        cd: u8,
    },
    VLoad {
        op: VLoadOp,
        vt: u8,
        elem: u8,
        base: u8,
        off: i16,
    },
    VStore {
        op: VStoreOp,
        vt: u8,
        elem: u8,
        base: u8,
        off: i16,
    },
    Vu {
        op: VuOp,
        vd: u8,
        vs: u8,
        vt: u8,
        e: u8,
        de: u8,
    },
    Unknown {
        word: u32,
    },
}

impl FastInstr {
    fn from_instr(instr: Instr, checkpoint: StatusCheckpoint) -> Self {
        match instr {
            Instr::Nop => Self::Nop,
            Instr::AluReg { op, rd, rs, rt } => Self::AluReg { op, rd, rs, rt },
            Instr::Shift { op, rd, rt, sa } => Self::Shift { op, rd, rt, sa },
            Instr::ShiftVar { op, rd, rt, rs } => Self::ShiftVar { op, rd, rt, rs },
            Instr::AluImm { op, rt, rs, imm } => match op {
                AluImmOp::Addi | AluImmOp::Addiu => Self::Addiu {
                    rt,
                    rs,
                    imm: imm as i16,
                },
                AluImmOp::Andi => Self::Andi { rt, rs, imm },
                AluImmOp::Ori => Self::Ori { rt, rs, imm },
                AluImmOp::Xori => Self::Xori { rt, rs, imm },
                AluImmOp::Slti => Self::Slti {
                    rt,
                    rs,
                    imm: imm as i16,
                },
                AluImmOp::Sltiu => Self::Sltiu {
                    rt,
                    rs,
                    imm: imm as i16,
                },
            },
            Instr::Lui { rt, imm } => Self::Lui { rt, imm },
            Instr::Load { op, rt, base, off } => Self::Load { op, rt, base, off },
            Instr::Store { op, rt, base, off } => Self::Store { op, rt, base, off },
            Instr::Branch { op, rs, rt, target } => match op {
                BranchOp::Beq => Self::Beq { rs, rt, target },
                BranchOp::Bne => Self::Bne { rs, rt, target },
            },
            Instr::BranchZ {
                op,
                rs,
                target,
                link,
            } => Self::BranchZ {
                op,
                rs,
                target,
                link,
            },
            Instr::Jump { target } => Self::Jump { target },
            Instr::Jal { target, ret } => Self::Jal { target, ret },
            Instr::Jr { rs } => Self::Jr { rs },
            Instr::Jalr { rd, rs, ret } => Self::Jalr { rd, rs, ret },
            Instr::Break => Self::Break,
            Instr::Mfc0 { rt, cop0: 4 } => match checkpoint {
                StatusCheckpoint::Exit => Self::Mfc0CheckpointExit { rt },
                StatusCheckpoint::Poll => Self::Mfc0CheckpointPoll { rt },
                StatusCheckpoint::None => Self::Mfc0 { rt, cop0: 4 },
            },
            Instr::Mfc0 { rt, cop0: 5 | 6 } => Self::Mfc0Zero { rt },
            Instr::Mfc0 { rt, cop0 } => Self::Mfc0 { rt, cop0 },
            Instr::Mtc0 { rt, cop0 } => Self::Mtc0 { rt, cop0 },
            Instr::Mfc2 { rt, vs, elem } => Self::Mfc2 { rt, vs, elem },
            Instr::Mtc2 { rt, vs, elem } => Self::Mtc2 { rt, vs, elem },
            Instr::Cfc2 { rt, cd } => Self::Cfc2 { rt, cd },
            Instr::Ctc2 { rt, cd } => Self::Ctc2 { rt, cd },
            Instr::VLoad {
                op,
                vt,
                elem,
                base,
                off,
            } => Self::VLoad {
                op,
                vt,
                elem,
                base,
                off,
            },
            Instr::VStore {
                op,
                vt,
                elem,
                base,
                off,
            } => Self::VStore {
                op,
                vt,
                elem,
                base,
                off,
            },
            Instr::Vu {
                op,
                vd,
                vs,
                vt,
                e,
                de,
            } => Self::Vu {
                op,
                vd,
                vs,
                vt,
                e,
                de,
            },
            Instr::Unknown { word } => Self::Unknown { word },
        }
    }

    #[inline(always)]
    const fn is_control_transfer(self) -> bool {
        matches!(
            self,
            Self::Beq { .. }
                | Self::Bne { .. }
                | Self::BranchZ { .. }
                | Self::Jump { .. }
                | Self::Jal { .. }
                | Self::Jr { .. }
                | Self::Jalr { .. }
        )
    }

    #[inline(always)]
    const fn is_straight_line_plain(self) -> bool {
        !matches!(
            self,
            Self::Beq { .. }
                | Self::Bne { .. }
                | Self::BranchZ { .. }
                | Self::Jump { .. }
                | Self::Jal { .. }
                | Self::Jr { .. }
                | Self::Jalr { .. }
                | Self::Break
                | Self::Mtc0 { .. }
                | Self::Unknown { .. }
        )
    }

    #[inline(always)]
    const fn is_straight_line_ckpt(self) -> bool {
        self.is_straight_line_plain()
            && !matches!(
                self,
                Self::Mfc0CheckpointExit { .. } | Self::Mfc0CheckpointPoll { .. }
            )
    }
}

fn poll_setup_instr(op: Instr) -> bool {
    matches!(
        op,
        Instr::Nop
            | Instr::AluImm { .. }
            | Instr::AluReg { .. }
            | Instr::Shift { .. }
            | Instr::ShiftVar { .. }
            | Instr::Lui { .. }
            | Instr::Load { .. }
            | Instr::Mtc0 { cop0: 0..=2, .. }
            | Instr::Mfc0 { cop0: 0..=6, .. }
    )
}

fn analyze_status_checkpoints(decoded: &[Instr; IMEM_WORDS]) -> ([StatusCheckpoint; IMEM_WORDS], bool) {
    const POLL_TAIL_STEPS: usize = 64;
    let mut sample = [StatusCheckpoint::None; IMEM_WORDS];
    let mut has_exit = false;
    for (i, point) in sample.iter_mut().enumerate() {
        let Instr::Mfc0 { rt, cop0: 4 } = decoded[i] else {
            continue;
        };
        let mut status = [false; 32];
        status[usize::from(rt)] = true;
        for j in i + 1..i + IMEM_WORDS {
            status[0] = false;
            let uses = |r: u8| status[usize::from(r)];
            let target = match decoded[j & (IMEM_WORDS - 1)] {
                Instr::Nop => continue,
                Instr::AluImm {
                    rt: dst, rs: src, ..
                }
                | Instr::Shift {
                    rd: dst, rt: src, ..
                } => {
                    status[usize::from(dst)] = uses(src);
                    continue;
                }
                Instr::AluReg { rd, rs, rt, .. } | Instr::ShiftVar { rd, rs, rt, .. } => {
                    status[usize::from(rd)] = uses(rs) || uses(rt);
                    continue;
                }
                Instr::Branch { target, rs, rt, .. } if rs != rt && (uses(rs) || uses(rt)) => {
                    target
                }
                Instr::BranchZ { target, rs, .. } if uses(rs) => target,
                _ => break,
            };
            let dest = ((usize::from(target)) & 0xfff) >> 2;
            let fallthrough_break = decoded[(j + 2) & (IMEM_WORDS - 1)] == Instr::Break;
            let prefix = (i + IMEM_WORDS - dest) % IMEM_WORDS;
            let loop_steps = prefix + (j - i) + 1;
            if fallthrough_break
                && loop_steps <= POLL_TAIL_STEPS
                && poll_setup_instr(decoded[(j + 1) & (IMEM_WORDS - 1)])
                && (dest..dest + prefix).all(|k| poll_setup_instr(decoded[k & (IMEM_WORDS - 1)]))
            {
                *point = StatusCheckpoint::Poll;
            } else if fallthrough_break || decoded[dest] == Instr::Break {
                *point = StatusCheckpoint::Exit;
                has_exit = true;
            }
            break;
        }
    }
    (sample, has_exit)
}

/// Strongly-typed pre-decoded 4 KiB RSP IMEM image ready for repeated
/// zero-allocation execution via [`run_cached_imem`].
#[derive(Clone, Debug)]
pub struct CachedImemProgram {
    raw_bytes: Box<[u8; IMEM_BYTES]>,
    words: Box<[u32; IMEM_WORDS]>,
    decoded: Box<[Instr; IMEM_WORDS]>,
    /// Interleaved `(Instr, OpTiming)` table for the trace fallback path.
    ops: Box<[(Instr, OpTiming); IMEM_WORDS]>,
    threaded: Box<[threaded::Op; IMEM_WORDS]>,
    transitions: Arc<Mutex<PipeBlockMemo>>,
    fast_timings: Box<[FastOpTiming; IMEM_WORDS]>,
    status_checkpoints: Box<[StatusCheckpoint; IMEM_WORDS]>,
    has_exit_checkpoints: bool,
    straight_plain: Box<[u16; IMEM_WORDS]>,
    straight_ckpt: Box<[u16; IMEM_WORDS]>,
    /// Number of interpreter steps (`straight_len + 1` for the terminating
    /// branch+delay) in a fusable basic block starting at `idx`, or `0` if the
    /// block does not end in a control transfer with a pure straight-line delay
    /// slot.
    fused_plain: Box<[u16; IMEM_WORDS]>,
    fused_ckpt: Box<[u16; IMEM_WORDS]>,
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
        let nop_timing = OpTiming::of(&Instr::Nop);
        let mut ops = Box::new([(Instr::Nop, nop_timing); IMEM_WORDS]);
        let mut fast_timings = Box::new([FastOpTiming::from_timing(&nop_timing); IMEM_WORDS]);
        for (i, (((&word, dst), op_slot), fast_t)) in words
            .iter()
            .zip(decoded.iter_mut())
            .zip(ops.iter_mut())
            .zip(fast_timings.iter_mut())
            .enumerate()
        {
            let instr = decode(word, 0x1000 + (i as u32) * 4);
            let timing = OpTiming::of(&instr);
            *dst = instr;
            *op_slot = (instr, timing);
            *fast_t = FastOpTiming::from_timing(&timing);
        }
        let (checkpoints, has_exit_checkpoints) = analyze_status_checkpoints(&decoded);
        let mut fast_instrs = Box::new([FastInstr::Nop; IMEM_WORDS]);
        for i in 0..IMEM_WORDS {
            fast_instrs[i] = FastInstr::from_instr(decoded[i], checkpoints[i]);
        }

        let mut straight_plain = Box::new([0u16; IMEM_WORDS]);
        let mut straight_ckpt = Box::new([0u16; IMEM_WORDS]);
        for i in (0..IMEM_WORDS).rev() {
            if fast_instrs[i].is_straight_line_plain() {
                straight_plain[i] = 1 + if i + 1 < IMEM_WORDS {
                    straight_plain[i + 1]
                } else {
                    0
                };
            }
            if fast_instrs[i].is_straight_line_ckpt() {
                straight_ckpt[i] = 1 + if i + 1 < IMEM_WORDS {
                    straight_ckpt[i + 1]
                } else {
                    0
                };
            }
        }

        let mut fused_plain = Box::new([0u16; IMEM_WORDS]);
        let mut fused_ckpt = Box::new([0u16; IMEM_WORDS]);
        for i in 0..IMEM_WORDS {
            let lp = usize::from(straight_plain[i]);
            let b_plain = i + lp;
            if b_plain < IMEM_WORDS
                && fast_instrs[b_plain].is_control_transfer()
                && fast_instrs[(b_plain + 1) & (IMEM_WORDS - 1)].is_straight_line_plain()
            {
                fused_plain[i] = (lp + 1) as u16;
            }
            let lc = usize::from(straight_ckpt[i]);
            let b_ckpt = i + lc;
            if b_ckpt < IMEM_WORDS
                && fast_instrs[b_ckpt].is_control_transfer()
                && fast_instrs[(b_ckpt + 1) & (IMEM_WORDS - 1)].is_straight_line_plain()
            {
                fused_ckpt[i] = (lc + 1) as u16;
            }
        }

        Self {
            raw_bytes: Box::new(*imem),
            words,
            decoded,
            ops,
            transitions: Arc::new(Mutex::new(PipeBlockMemo::new())),
            threaded: Box::new(std::array::from_fn(|i| threaded::Op::compile(fast_instrs[i]))),
            fast_timings,
            status_checkpoints: Box::new(checkpoints),
            has_exit_checkpoints,
            straight_plain,
            straight_ckpt,
            fused_plain,
            fused_ckpt,
            fast_hash,
        }
    }

    /// Number of 32-bit instructions in this IMEM image (`1024`).
    pub const fn word_count(&self) -> usize {
        IMEM_WORDS
    }

    /// Exact raw 4 KiB big-endian IMEM bytes this program was compiled from.
    pub fn raw_bytes(&self) -> &[u8; IMEM_BYTES] {
        &self.raw_bytes
    }

    /// Whether this IMEM image contains any `SP_STATUS` exit checkpoints that
    /// require yielding on a raw kick before observing `BREAK`.
    pub const fn has_status_checkpoints(&self) -> bool {
        self.has_exit_checkpoints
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
    /// Generation hint `(imem_generation, entry_index)` used only to pick which
    /// slot to verify first via exact 4 KiB byte equality.
    last_gen_hint: Option<(u64, usize)>,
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

    /// Look up `imem` using `imem_generation` as a slot hint before falling
    /// back to hashing, while still proving exact 4 KiB byte equality on every
    /// hit so save-state restores or session resets can never alias stale code.
    pub fn get_or_compile_with_generation(
        &mut self,
        imem: &[u8; IMEM_BYTES],
        imem_generation: u64,
    ) -> (std::sync::Arc<CachedImemProgram>, ImemCacheLookup) {
        if let Some(first) = self.entries.first() {
            if *first.raw_bytes == *imem {
                self.hits = self.hits.saturating_add(1);
                self.last_gen_hint = Some((imem_generation, 0));
                return (std::sync::Arc::clone(first), ImemCacheLookup::Hit);
            }
        }
        if let Some((hint_gen, pos)) = self.last_gen_hint {
            if hint_gen == imem_generation && pos > 0 && pos < self.entries.len() {
                if *self.entries[pos].raw_bytes == *imem {
                    self.hits = self.hits.saturating_add(1);
                    let entry = self.entries.remove(pos);
                    self.entries.insert(0, entry);
                    self.last_gen_hint = Some((imem_generation, 0));
                    return (std::sync::Arc::clone(&self.entries[0]), ImemCacheLookup::Hit);
                }
            }
        }
        let result = self.get_or_compile_with_status(imem);
        self.last_gen_hint = Some((imem_generation, 0));
        result
    }

    pub fn get_or_compile_with_status(
        &mut self,
        imem: &[u8; IMEM_BYTES],
    ) -> (std::sync::Arc<CachedImemProgram>, ImemCacheLookup) {
        if let Some(first) = self.entries.first() {
            if *first.raw_bytes == *imem {
                self.hits = self.hits.saturating_add(1);
                return (std::sync::Arc::clone(first), ImemCacheLookup::Hit);
            }
        }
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

/// Why [`CachedImemProgram::run_checkpointed_slice`] returned early on
/// `RspExitReason::StepLimit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RspCheckpointStop {
    Poll(RspPoll),
    Checkpoint,
    Budget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckpointStop {
    None,
    Exit,
    Poll,
}

impl CachedImemProgram {
    /// Execute a raw-kick slice up to `budget` steps while stopping cleanly at
    /// `SP_STATUS` exit checkpoints (`ran + steps != 0`), right after effective
    /// `MTC0 SP_STATUS` signal/interrupt writes (standalone or in a branch
    /// delay slot), and delegating poll checkpoints to
    /// [`Self::run_pollable_slice`], without bouncing out of the hot
    /// interpreter loop on ordinary branches.
    pub fn run_checkpointed_slice(
        &self,
        mut pc: u32,
        machine: &mut RspMachine<'_>,
        budget: u64,
        ran: u64,
    ) -> (InterpreterResult, RspCheckpointStop) {
        if machine.ctx.resume_address != 0 {
            pc = machine.ctx.resume_address;
        }
        let pos = ((pc as usize) & 0xfff) >> 2;
        let entry_sample = if machine.ctx.resume_delay {
            StatusCheckpoint::None
        } else {
            self.status_checkpoints[pos]
        };
        if ran != 0 && entry_sample == StatusCheckpoint::Exit {
            return (
                InterpreterResult {
                    reason: RspExitReason::StepLimit,
                    pc,
                    steps: 0,
                    rsp_cycles: 0,
                },
                RspCheckpointStop::Checkpoint,
            );
        }
        if budget == 0 {
            return (
                InterpreterResult {
                    reason: RspExitReason::StepLimit,
                    pc,
                    steps: 0,
                    rsp_cycles: 0,
                },
                RspCheckpointStop::Budget,
            );
        }
        if entry_sample == StatusCheckpoint::Poll {
            let (result, poll) = self.run_pollable_slice(pc, machine, budget);
            let stop = poll.map_or(RspCheckpointStop::Budget, RspCheckpointStop::Poll);
            return (result, stop);
        }

        let trace_active = !crate::rsp::recomp::content_safe_diagnostics()
            && matches!(rsp_execution_trace(), RspExecutionTrace::Enabled { .. });
        if trace_active {
            return self.run_checkpointed_slice_traced(pc, machine, budget, ran);
        }

        let (result, stop) = run_cached_imem_fast_inner::<true>(self, pc, machine, budget, ran);
        match stop {
            CheckpointStop::Poll => {
                let remaining = budget.saturating_sub(result.steps);
                if remaining == 0 {
                    return (result, RspCheckpointStop::Budget);
                }
                let (mut tail, poll) = self.run_pollable_slice(result.pc, machine, remaining);
                tail.steps += result.steps;
                tail.rsp_cycles += result.rsp_cycles;
                let stop = poll.map_or(RspCheckpointStop::Budget, RspCheckpointStop::Poll);
                (tail, stop)
            }
            CheckpointStop::Exit => (result, RspCheckpointStop::Checkpoint),
            CheckpointStop::None => (result, RspCheckpointStop::Budget),
        }
    }

    fn run_checkpointed_slice_traced(
        &self,
        mut pc: u32,
        machine: &mut RspMachine<'_>,
        budget: u64,
        ran: u64,
    ) -> (InterpreterResult, RspCheckpointStop) {
        let mut steps = 0u64;
        let mut cycles = 0u64;
        loop {
            let pos = ((pc as usize) & 0xfff) >> 2;
            let sample = if machine.ctx.resume_delay {
                StatusCheckpoint::None
            } else {
                self.status_checkpoints[pos]
            };
            if ran + steps != 0 && sample == StatusCheckpoint::Exit {
                return (
                    InterpreterResult {
                        reason: RspExitReason::StepLimit,
                        pc,
                        steps,
                        rsp_cycles: cycles,
                    },
                    RspCheckpointStop::Checkpoint,
                );
            }
            if steps == budget {
                return (
                    InterpreterResult {
                        reason: RspExitReason::StepLimit,
                        pc,
                        steps,
                        rsp_cycles: cycles,
                    },
                    RspCheckpointStop::Budget,
                );
            }
            if sample == StatusCheckpoint::Poll {
                let (mut result, poll) = self.run_pollable_slice(pc, machine, budget - steps);
                result.steps += steps;
                result.rsp_cycles += cycles;
                let stop = poll.map_or(RspCheckpointStop::Budget, RspCheckpointStop::Poll);
                return (result, stop);
            }
            let mut result = run_cached_imem(self, pc, machine, 1);
            steps += result.steps;
            cycles += result.rsp_cycles;
            if result.reason != RspExitReason::StepLimit {
                result.steps = steps;
                result.rsp_cycles = cycles;
                return (result, RspCheckpointStop::Checkpoint);
            }
            pc = result.pc;
            if machine.has_signal_writes() {
                return (
                    InterpreterResult {
                        reason: RspExitReason::StepLimit,
                        pc,
                        steps,
                        rsp_cycles: cycles,
                    },
                    RspCheckpointStop::Checkpoint,
                );
            }
        }
    }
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
        return run_cached_imem_fast_inner::<false>(program, pc, machine, step_budget, 0).0;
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

/// Outlined non-zero MFC0 helper so `read_cp0`'s `rcp_trace` TLS check is never
/// hoisted into the hot straight-line interpreter prologue.
#[cold]
#[inline(never)]
fn exec_mfc0_cold(machine: &mut RspMachine<'_>, rt: u8, cop0: u8) {
    let value = machine.read_cp0(cop0);
    machine.set_reg(rt & 31, value);
}

#[inline(always)]
fn exec_fast_straight_op(machine: &mut RspMachine<'_>, instr: FastInstr) {
    match instr {
        FastInstr::Nop => {}
        FastInstr::Lui { rt, imm } => {
            machine.set_reg(rt & 31, u32::from(imm) << 16);
        }
        FastInstr::Addiu { rt, rs, imm } => {
            machine.set_reg(rt & 31, machine.reg(rs & 31).wrapping_add(i32::from(imm) as u32));
        }
        FastInstr::Andi { rt, rs, imm } => {
            machine.set_reg(rt & 31, machine.reg(rs & 31) & u32::from(imm));
        }
        FastInstr::Ori { rt, rs, imm } => {
            machine.set_reg(rt & 31, machine.reg(rs & 31) | u32::from(imm));
        }
        FastInstr::Xori { rt, rs, imm } => {
            machine.set_reg(rt & 31, machine.reg(rs & 31) ^ u32::from(imm));
        }
        FastInstr::Slti { rt, rs, imm } => {
            machine.set_reg(rt & 31, u32::from((machine.reg(rs & 31) as i32) < i32::from(imm)));
        }
        FastInstr::Sltiu { rt, rs, imm } => {
            machine.set_reg(
                rt & 31,
                u32::from(machine.reg(rs & 31) < (i32::from(imm) as u32)),
            );
        }
        FastInstr::AluReg { op, rd, rs, rt } => {
            exec_alu_reg(machine, op, rd, rs, rt);
        }
        FastInstr::Shift { op, rd, rt, sa } => {
            exec_shift(machine, op, rd, rt, u32::from(sa), None);
        }
        FastInstr::ShiftVar { op, rd, rt, rs } => {
            exec_shift(machine, op, rd, rt, 0, Some(rs));
        }
        FastInstr::Load { op, rt, base, off } => {
            exec_load(machine, op, rt, base, off);
        }
        FastInstr::Store { op, rt, base, off } => {
            exec_store(machine, op, rt, base, off);
        }
        FastInstr::Mfc0Zero { rt } => {
            machine.set_reg(rt & 31, 0);
        }
        FastInstr::Mfc0 { rt, cop0 } => {
            exec_mfc0_cold(machine, rt, cop0);
        }
        FastInstr::Mfc0CheckpointExit { rt } | FastInstr::Mfc0CheckpointPoll { rt } => {
            exec_mfc0_cold(machine, rt, 4);
        }
        FastInstr::Mfc2 { rt, vs, elem } => {
            let value = machine.mfc2(vs, elem);
            machine.set_reg(rt & 31, value);
        }
        FastInstr::Mtc2 { rt, vs, elem } => {
            let value = machine.reg(rt & 31);
            machine.mtc2(vs, elem, value);
        }
        FastInstr::Cfc2 { rt, cd } => {
            let value = machine.cfc2(cd);
            machine.set_reg(rt & 31, value);
        }
        FastInstr::Ctc2 { rt, cd } => {
            let value = machine.reg(rt & 31);
            machine.ctc2(cd, value);
        }
        FastInstr::VLoad {
            op,
            vt,
            elem,
            base,
            off,
        } => {
            let value = machine.reg(base & 31);
            machine.vload(op, vt, elem, value, off);
        }
        FastInstr::VStore {
            op,
            vt,
            elem,
            base,
            off,
        } => {
            let value = machine.reg(base & 31);
            machine.vstore(op, vt, elem, value, off);
        }
        FastInstr::Vu {
            op,
            vd,
            vs,
            vt,
            e,
            de,
        } => {
            super::ops::dispatch_fast(machine.vu(), op, vd, vs, vt, e, de);
        }
        _ => unreachable!("non-straight-line op in straight-line block"),
    }
}

#[inline(always)]
fn run_fast_delay(
    machine: &mut RspMachine<'_>,
    delay_instr: FastInstr,
    delay_timing: &FastOpTiming,
    delay_pc: u32,
    resume_pc: u32,
    step: RspDpEndStep,
    maybe_pending_event: &mut bool,
) -> Option<RspExitReason> {
    let taken = resume_pc != next_pc(delay_pc);
    machine
        .pipeline
        .issue_fast_resolving_previous(delay_timing, delay_pc, Slot::Delay { taken });
    match delay_instr {
        FastInstr::Nop => None,
        FastInstr::Mtc0 { rt, cop0 } => {
            let value = machine.reg(rt & 31);
            if cop0 == 4 {
                machine.record_signal_write(value);
            }
            let reason = machine.write_cp0_at_step(cop0, value, step);
            *maybe_pending_event = true;
            if waits_for_host(reason) {
                machine.ctx.resume_address = resume_pc;
            }
            reason
        }
        FastInstr::Break => {
            machine.break_rsp();
            Some(RspExitReason::Broke)
        }
        FastInstr::Unknown { word } => Some(trap_unknown(delay_pc, word)),
        FastInstr::Beq { .. }
        | FastInstr::Bne { .. }
        | FastInstr::BranchZ { .. }
        | FastInstr::Jump { .. }
        | FastInstr::Jal { .. }
        | FastInstr::Jr { .. }
        | FastInstr::Jalr { .. } => {
            // Reconstruct the exact `Instr` only on the fatal trap path.
            let illegal = match delay_instr {
                FastInstr::Beq { rs, rt, target } => Instr::Branch {
                    op: BranchOp::Beq,
                    rs,
                    rt,
                    target,
                },
                FastInstr::Bne { rs, rt, target } => Instr::Branch {
                    op: BranchOp::Bne,
                    rs,
                    rt,
                    target,
                },
                FastInstr::BranchZ {
                    op,
                    rs,
                    target,
                    link,
                } => Instr::BranchZ {
                    op,
                    rs,
                    target,
                    link,
                },
                FastInstr::Jump { target } => Instr::Jump { target },
                FastInstr::Jal { target, ret } => Instr::Jal { target, ret },
                FastInstr::Jr { rs } => Instr::Jr { rs },
                FastInstr::Jalr { rd, rs, ret } => Instr::Jalr { rd, rs, ret },
                _ => unreachable!(),
            };
            trap_delay_slot_control(delay_pc, illegal)
        }
        other => {
            exec_fast_straight_op(machine, other);
            None
        }
    }
}

/// Cold miss path for a memoized fused basic block (`straight_len` sequential
/// ops + terminating control transfer + pure straight-line delay slot).
#[cold]
#[inline(never)]
fn advance_fused_pipeline_miss(
    pipe: &mut RspPipeline,
    memo: &mut PipeBlockMemo,
    fast_timings: &[FastOpTiming; IMEM_WORDS],
    idx: usize,
    run_len: usize,
    pc: u32,
    taken: bool,
    key: u32,
) {
    let entry = pipe.snapshot_relative();
    let start_cycles = pipe.cycles();
    if run_len > 0 {
        pipe.issue_fast_slice(&fast_timings[idx..idx + run_len], pc);
    }
    let branch_idx = idx + run_len;
    let branch_pc = canonical_rsp_pc(pc.wrapping_add((run_len as u32) * 4));
    let delay_idx = (branch_idx + 1) & (IMEM_WORDS - 1);
    let delay_pc = next_pc(branch_pc);
    pipe.issue_fast_resolving_previous(&fast_timings[branch_idx], branch_pc, Slot::Sequential);
    pipe.issue_fast_resolving_previous(&fast_timings[delay_idx], delay_pc, Slot::Delay { taken });
    let delta = pipe.cycles() - start_cycles;
    let end = pipe.snapshot_relative();
    memo.record(key, entry, delta, end);
}

/// Cold miss path for a memoized non-fused straight-line run.
#[cold]
#[inline(never)]
fn advance_straight_pipeline_miss(
    pipe: &mut RspPipeline,
    memo: &mut PipeBlockMemo,
    fast_timings: &[FastOpTiming; IMEM_WORDS],
    idx: usize,
    run_len: usize,
    pc: u32,
    key: u32,
) {
    let entry = pipe.snapshot_relative();
    let start_cycles = pipe.cycles();
    pipe.issue_fast_slice(&fast_timings[idx..idx + run_len], pc);
    let delta = pipe.cycles() - start_cycles;
    let end = pipe.snapshot_relative();
    memo.record(key, entry, delta, end);
}

/// Fast path for [`run_cached_imem`] and [`CachedImemProgram::run_checkpointed_slice`]
/// over a full 4 KiB IMEM bank when execution tracing is inactive: fuses
/// straight-line runs and basic blocks with O(1) exact memoized pipeline
/// transitions, eliminates per-branch checkpoint exits, and hoists one-shot
/// resume/trace checks.
fn run_cached_imem_fast_inner<const CHECKPOINTS: bool>(
    program: &CachedImemProgram,
    pc: u32,
    machine: &mut RspMachine<'_>,
    step_budget: u64,
    ran: u64,
) -> (InterpreterResult, CheckpointStop) {
    assert!(step_budget > 0, "RSP interpreter budget must be nonzero");

    let threaded = program.threaded.as_ref();
    let fast_timings = program.fast_timings.as_ref();
    let ops = program.ops.as_ref();
    let straight_lens = if CHECKPOINTS {
        program.straight_ckpt.as_ref()
    } else {
        program.straight_plain.as_ref()
    };
    let fused_blocks = if CHECKPOINTS {
        program.fused_ckpt.as_ref()
    } else {
        program.fused_plain.as_ref()
    };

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
    // Conservatively assume a prior slice could have left a pending CP0
    // signal/release event; cleared after the first instruction issues and
    // only re-armed by MTC0.
    let mut maybe_pending_event = true;

    if std::mem::take(&mut machine.ctx.resume_delay) {
        let idx = ((pc as usize) >> 2) & (IMEM_WORDS - 1);
        steps = 1;
        let target = machine.ctx.jump_target;
        let step = RspDpEndStep::new(step_base.saturating_add(1));
        let (delay_instr, ref delay_timing) = ops[idx];
        let reason = run_delay(machine, Some((delay_instr, delay_timing)), pc, target, step);
        if !CHECKPOINTS || reason.is_some() {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return (
                InterpreterResult {
                    reason: reason.unwrap_or(RspExitReason::StepLimit),
                    pc: target,
                    steps,
                    rsp_cycles: machine.pipeline.cycles() - cycle_base,
                },
                CheckpointStop::None,
            );
        }
        pc = target;
        // Delay slot may have been an MTC0 that re-armed a pending event.
        maybe_pending_event = matches!(delay_instr, Instr::Mtc0 { .. });
        if maybe_pending_event && machine.has_signal_writes() {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return (
                InterpreterResult {
                    reason: RspExitReason::StepLimit,
                    pc,
                    steps,
                    rsp_cycles: machine.pipeline.cycles() - cycle_base,
                },
                CheckpointStop::Exit,
            );
        }
    }

    let rcp_trace = fn64_runtime::rcp_trace::active();
    let single_step_budget = step_budget == 1;
    // A coherence hook can re-enter with the same image. Never wait for an
    // active caller or reuse any state other than exact timing transitions.
    let mut shared = program.transitions.try_lock();
    let mut private;
    let pipe_memo = match &mut shared {
        Ok(memo) => &mut **memo,
        Err(_) => {
            private = PipeBlockMemo::new();
            &mut private
        }
    };
    let mut chain = super::pipeline::IssueChain::default();

    loop {
        let idx = ((pc as usize) >> 2) & (IMEM_WORDS - 1);
        let remaining = step_budget - steps;

        // Fused basic-block fast path: executes `run_len` straight-line ops,
        // evaluates the terminating branch/jump, runs its pure straight-line
        // delay slot, and advances `RspPipeline` in O(1) via `PipeBlockMemo`.
        let fused = usize::from(fused_blocks[idx]);
        if fused != 0
            && !maybe_pending_event
            && !rcp_trace
            && !single_step_budget
            && remaining >= fused as u64
        {
            let run_len = fused - 1;
            if run_len > 0 {
                threaded::execute(machine, &threaded[idx..idx + run_len]);
            }
            let branch_idx = idx + run_len;
            let branch_pc = canonical_rsp_pc(pc.wrapping_add((run_len as u32) * 4));
            let fallthrough = canonical_rsp_pc(branch_pc.wrapping_add(8));
            let resume = match threaded[branch_idx].instr {
                FastInstr::Beq { rs, rt, target } => {
                    if machine.reg(rs & 31) == machine.reg(rt & 31) {
                        u32::from(target)
                    } else {
                        fallthrough
                    }
                }
                FastInstr::Bne { rs, rt, target } => {
                    if machine.reg(rs & 31) != machine.reg(rt & 31) {
                        u32::from(target)
                    } else {
                        fallthrough
                    }
                }
                FastInstr::BranchZ {
                    op,
                    rs,
                    target,
                    link,
                } => {
                    let value = machine.reg(rs & 31) as i32;
                    let cond = match op {
                        BranchZOp::Blez => value <= 0,
                        BranchZOp::Bgtz => value > 0,
                        BranchZOp::Bltz => value < 0,
                        BranchZOp::Bgez => value >= 0,
                    };
                    if let Some(ret) = link {
                        machine.set_reg(31, u32::from(ret));
                    }
                    if cond {
                        u32::from(target)
                    } else {
                        fallthrough
                    }
                }
                FastInstr::Jump { target } => u32::from(target),
                FastInstr::Jal { target, ret } => {
                    machine.set_reg(31, u32::from(ret));
                    u32::from(target)
                }
                FastInstr::Jr { rs } => canonical_rsp_pc(machine.reg(rs & 31)),
                FastInstr::Jalr { rd, rs, ret } => {
                    let target = canonical_rsp_pc(machine.reg(rs & 31));
                    machine.set_reg(rd & 31, u32::from(ret));
                    target
                }
                _ => unreachable!("fused block must end in a control transfer"),
            };
            let delay_idx = (branch_idx + 1) & (IMEM_WORDS - 1);
            let delay_instr = threaded[delay_idx].instr;
            if !matches!(delay_instr, FastInstr::Nop) {
                threaded::execute_one(machine, &threaded[delay_idx]);
            }
            let taken = resume != fallthrough;
            let key = ((idx as u32) << 1) | u32::from(taken);
            if !chain.advance(pipe_memo, key, &mut machine.pipeline) {
                advance_fused_pipeline_miss(
                    &mut machine.pipeline,
                    pipe_memo,
                    fast_timings,
                    idx,
                    run_len,
                    pc,
                    taken,
                    key,
                );
            }
            steps += fused as u64;
            pc = resume;
            continue;
        }

        chain.finish(pipe_memo, &mut machine.pipeline);
        if steps == step_budget {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return (
                InterpreterResult {
                    reason: RspExitReason::StepLimit,
                    pc,
                    steps,
                    rsp_cycles: machine.pipeline.cycles() - cycle_base,
                },
                CheckpointStop::None,
            );
        }
        // Non-fused straight-line run (e.g. budget tail, or ending in MTC0 /
        // BREAK / SP_STATUS checkpoint): memoize full runs in O(1), or issue
        // the exact remaining slice on a budget cut.
        let straight_full = usize::from(straight_lens[idx]);
        if straight_full >= 2 && !maybe_pending_event && !rcp_trace {
            let run_len = (straight_full as u64).min(remaining) as usize;
            if run_len == straight_full {
                // A checkpoint can shorten this run at the same PC.
                let key = 0x10000 | ((straight_full as u32) << 17) | (idx as u32);
                if !pipe_memo.lookup_and_apply(key, &mut machine.pipeline) {
                    advance_straight_pipeline_miss(
                        &mut machine.pipeline,
                        pipe_memo,
                        fast_timings,
                        idx,
                        run_len,
                        pc,
                        key,
                    );
                }
            } else {
                machine
                    .pipeline
                    .issue_fast_slice(&fast_timings[idx..idx + run_len], pc);
            }
            threaded::execute(machine, &threaded[idx..idx + run_len]);
            steps += run_len as u64;
            pc = canonical_rsp_pc(pc.wrapping_add((run_len as u32) * 4));
            continue;
        }

        let instr = threaded[idx].instr;
        if CHECKPOINTS {
            match instr {
                FastInstr::Mfc0CheckpointExit { .. } if ran + steps != 0 => {
                    machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
                    return (
                        InterpreterResult {
                            reason: RspExitReason::StepLimit,
                            pc,
                            steps,
                            rsp_cycles: machine.pipeline.cycles() - cycle_base,
                        },
                        CheckpointStop::Exit,
                    );
                }
                FastInstr::Mfc0CheckpointPoll { .. } => {
                    machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
                    return (
                        InterpreterResult {
                            reason: RspExitReason::StepLimit,
                            pc,
                            steps,
                            rsp_cycles: machine.pipeline.cycles() - cycle_base,
                        },
                        CheckpointStop::Poll,
                    );
                }
                _ => {}
            }
        }

        steps += 1;
        if maybe_pending_event {
            machine.issue_instruction(&ops[idx].1, pc, Slot::Sequential);
            maybe_pending_event = false;
        } else {
            machine
                .pipeline
                .issue_fast_resolving_previous(&fast_timings[idx], pc, Slot::Sequential);
        }

        // Compute control-transfer target in one place so `run_fast_delay`
        // (and its straight-line dispatch table) is only emitted once.
        let mut control_resume: Option<u32> = None;
        let reason = match instr {
            FastInstr::Beq { rs, rt, target } => {
                let taken = machine.reg(rs & 31) == machine.reg(rt & 31);
                let resume = if taken {
                    u32::from(target)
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
                control_resume = Some(resume);
                None
            }
            FastInstr::Bne { rs, rt, target } => {
                let taken = machine.reg(rs & 31) != machine.reg(rt & 31);
                let resume = if taken {
                    u32::from(target)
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
                control_resume = Some(resume);
                None
            }
            FastInstr::BranchZ {
                op,
                rs,
                target,
                link,
            } => {
                let value = machine.reg(rs & 31) as i32;
                let taken = match op {
                    BranchZOp::Blez => value <= 0,
                    BranchZOp::Bgtz => value > 0,
                    BranchZOp::Bltz => value < 0,
                    BranchZOp::Bgez => value >= 0,
                };
                if let Some(ret) = link {
                    machine.set_reg(31, u32::from(ret));
                }
                let resume = if taken {
                    u32::from(target)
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
                control_resume = Some(resume);
                None
            }
            FastInstr::Jump { target } => {
                control_resume = Some(u32::from(target));
                None
            }
            FastInstr::Jal { target, ret } => {
                machine.set_reg(31, u32::from(ret));
                control_resume = Some(u32::from(target));
                None
            }
            FastInstr::Jr { rs } => {
                control_resume = Some(canonical_rsp_pc(machine.reg(rs & 31)));
                None
            }
            FastInstr::Jalr { rd, rs, ret } => {
                let resume = canonical_rsp_pc(machine.reg(rs & 31));
                machine.set_reg(rd & 31, u32::from(ret));
                control_resume = Some(resume);
                None
            }
            FastInstr::Break => {
                machine.break_rsp();
                pc = next_pc(pc);
                Some(RspExitReason::Broke)
            }
            FastInstr::Mtc0 { rt, cop0 } => {
                let value = machine.reg(rt & 31);
                if cop0 == 4 {
                    machine.record_signal_write(value);
                }
                let reason = machine.write_cp0_at_step(
                    cop0,
                    value,
                    RspDpEndStep::new(step_base.saturating_add(steps)),
                );
                maybe_pending_event = true;
                if waits_for_host(reason) {
                    machine.ctx.resume_address = next_pc(pc);
                } else {
                    pc = next_pc(pc);
                }
                reason
            }
            FastInstr::Unknown { word } => Some(trap_unknown(pc, word)),
            other => {
                exec_fast_straight_op(machine, other);
                pc = next_pc(pc);
                None
            }
        };

        let reason = if let Some(resume) = control_resume {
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
                pc = resume;
                run_fast_delay(
                    machine,
                    threaded[delay_idx].instr,
                    &fast_timings[delay_idx],
                    delay_pc,
                    resume,
                    RspDpEndStep::new(step_base.saturating_add(steps)),
                    &mut maybe_pending_event,
                )
            }
        } else {
            reason
        };

        if let Some(reason) = reason {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return (
                InterpreterResult {
                    reason,
                    pc,
                    steps,
                    rsp_cycles: machine.pipeline.cycles() - cycle_base,
                },
                CheckpointStop::None,
            );
        }

        // Suspend checkpointed raw-kick slices right after an effective
        // MTC0 SP_STATUS signal/interrupt write (standalone or delay slot) so
        // the deferred write publishes and CPU RDRAM/status updates land before
        // subsequent RSP DMAs or status reads.
        if CHECKPOINTS && maybe_pending_event && machine.has_signal_writes() {
            machine.ctx.steps = machine.ctx.steps.saturating_add(steps);
            return (
                InterpreterResult {
                    reason: RspExitReason::StepLimit,
                    pc,
                    steps,
                    rsp_cycles: machine.pipeline.cycles() - cycle_base,
                },
                CheckpointStop::Exit,
            );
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

#[inline(always)]
fn exec_alu_imm(machine: &mut RspMachine<'_>, op: AluImmOp, rt: u8, rs: u8, imm: u16) {
    let signed = imm as i16 as i32 as u32;
    let lhs = machine.reg(rs & 31);
    let value = match op {
        AluImmOp::Addi | AluImmOp::Addiu => lhs.wrapping_add(signed),
        AluImmOp::Andi => lhs & imm as u32,
        AluImmOp::Ori => lhs | imm as u32,
        AluImmOp::Xori => lhs ^ imm as u32,
        AluImmOp::Slti => ((lhs as i32) < imm as i16 as i32) as u32,
        AluImmOp::Sltiu => (lhs < signed) as u32,
    };
    machine.set_reg(rt & 31, value);
}

#[inline(always)]
fn exec_alu_reg(machine: &mut RspMachine<'_>, op: AluRegOp, rd: u8, rs: u8, rt: u8) {
    let lhs = machine.reg(rs & 31);
    let rhs = machine.reg(rt & 31);
    let value = match op {
        AluRegOp::Add | AluRegOp::Addu => lhs.wrapping_add(rhs),
        AluRegOp::Sub | AluRegOp::Subu => lhs.wrapping_sub(rhs),
        AluRegOp::And => lhs & rhs,
        AluRegOp::Or => lhs | rhs,
        AluRegOp::Xor => lhs ^ rhs,
        AluRegOp::Nor => !(lhs | rhs),
        AluRegOp::Slt => ((lhs as i32) < (rhs as i32)) as u32,
        AluRegOp::Sltu => (lhs < rhs) as u32,
    };
    machine.set_reg(rd & 31, value);
}

#[inline(always)]
fn exec_shift(
    machine: &mut RspMachine<'_>,
    op: ShiftOp,
    rd: u8,
    rt: u8,
    immediate: u32,
    variable: Option<u8>,
) {
    let amount = variable.map_or(immediate, |reg| machine.reg(reg & 31) & 31);
    let rhs = machine.reg(rt & 31);
    let value = match op {
        ShiftOp::Sll => rhs << amount,
        ShiftOp::Srl => rhs >> amount,
        ShiftOp::Sra => ((rhs as i32) >> amount) as u32,
    };
    machine.set_reg(rd & 31, value);
}

#[inline(always)]
fn exec_load(machine: &mut RspMachine<'_>, op: LoadOp, rt: u8, base: u8, off: i16) {
    let addr = machine.reg(base & 31).wrapping_add(off as i32 as u32);
    let value = match op {
        LoadOp::Lb => machine.load_b(addr),
        LoadOp::Lbu => machine.load_bu(addr),
        LoadOp::Lh => machine.load_h(addr),
        LoadOp::Lhu => machine.load_hu(addr),
        LoadOp::Lw => machine.load_w(addr),
    };
    machine.set_reg(rt & 31, value);
}

#[inline(always)]
fn exec_store(machine: &mut RspMachine<'_>, op: StoreOp, rt: u8, base: u8, off: i16) {
    let addr = machine.reg(base & 31).wrapping_add(off as i32 as u32);
    let value = machine.reg(rt & 31);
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

    pub(super) fn encode_imem_bytes(words: &[u32]) -> [u8; IMEM_BYTES] {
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

    fn assert_machines_bit_exact(a: &mut RspMachine<'_>, b: &mut RspMachine<'_>, ctx: &str) {
        assert_eq!(a.ctx.r, b.ctx.r, "GPR mismatch: {ctx}");
        assert_eq!(a.ctx.steps, b.ctx.steps, "ctx.steps mismatch: {ctx}");
        assert_eq!(
            a.ctx.resume_address, b.ctx.resume_address,
            "resume_address mismatch: {ctx}"
        );
        assert_eq!(
            a.ctx.resume_delay, b.ctx.resume_delay,
            "resume_delay mismatch: {ctx}"
        );
        assert_eq!(
            a.ctx.jump_target, b.ctx.jump_target,
            "jump_target mismatch: {ctx}"
        );
        assert_eq!(
            a.pipeline.cycles(),
            b.pipeline.cycles(),
            "pipeline cycles mismatch: {ctx}"
        );
        assert_eq!(
            a.pipeline.snapshot_relative(),
            b.pipeline.snapshot_relative(),
            "pipeline relative state mismatch: {ctx}"
        );
        assert_eq!(a.vu().regs.r, b.vu().regs.r, "VU regs mismatch: {ctx}");
        for lane in 0..8 {
            assert_eq!(
                (
                    a.vu().acc.read_hi(lane),
                    a.vu().acc.read_mid(lane),
                    a.vu().acc.read_lo(lane),
                ),
                (
                    b.vu().acc.read_hi(lane),
                    b.vu().acc.read_mid(lane),
                    b.vu().acc.read_lo(lane),
                ),
                "VU acc lane {lane} mismatch: {ctx}"
            );
        }
        assert_eq!(
            (
                a.vu().flags.vco,
                a.vu().flags.vcc,
                a.vu().flags.vce,
                a.vu().div_in,
                a.vu().div_out,
                a.vu().div_in_loaded,
            ),
            (
                b.vu().flags.vco,
                b.vu().flags.vcc,
                b.vu().flags.vce,
                b.vu().div_in,
                b.vu().div_out,
                b.vu().div_in_loaded,
            ),
            "VU flags/div mismatch: {ctx}"
        );
        assert_eq!(a.dmem.as_bytes(), b.dmem.as_bytes(), "DMEM mismatch: {ctx}");
    }

    fn seed_test_dmem(machine: &mut RspMachine<'_>) {
        let mut bytes = [0u8; 4096];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(37)) ^ (i >> 3) ^ 0x5A) as u8;
        }
        machine.dmem.as_bytes_mut().copy_from_slice(&bytes);
    }

    #[test]
    fn cached_imem_matches_run_imem_across_wrapped_dmem_and_every_budget_cut() {
        let mut words = vec![0u32; IMEM_WORDS];
        let enc_vu = |op: u32, vd: u32, vs: u32, vt: u32, e: u32| {
            (0x12 << 26) | (1 << 25) | ((e & 0xF) << 21) | (vt << 16) | (vs << 11) | (vd << 6) | op
        };
        let mut code: Vec<u32> = Vec::new();

        // 0..: wrapped DMEM scalar + vector loads/stores around 0x0ffe..0x1002.
        code.push((0x09 << 26) | (1 << 16) | 0x0ffe); // addiu r1, r0, 0x0ffe
        code.push((0x09 << 26) | (2 << 16) | 6); // addiu r2, r0, 6 (loop count)
        code.push((0x09 << 26) | (3 << 16) | 0x1234); // addiu r3, r0, 0x1234
        code.push((0x2b << 26) | (1 << 21) | (3 << 16) | 0); // sw r3, 0(r1) -> wraps DMEM!
        code.push((0x23 << 26) | (1 << 21) | (4 << 16) | 0); // lw r4, 0(r1) -> wraps DMEM!
        code.push((0x32 << 26) | (1 << 21) | (1 << 16) | (4 << 11)); // lqv v1, 0(r1) -> wraps DMEM!
        code.push((0x32 << 26) | (1 << 21) | (2 << 16) | (4 << 11) | 1); // lqv v2, 16(r1)
        code.push((0x10 << 26) | (5 << 16) | (5 << 11)); // mfc0 r5, c5 (Mfc0Zero)
        code.push((0x10 << 26) | (6 << 16) | (6 << 11)); // mfc0 r6, c6 (Mfc0Zero)
        // Loop header (straight-line VU + scalar + non-NOP delay slot).
        let loop_idx = code.len();
        code.push(enc_vu(0x0f, 3, 1, 2, 0)); // vmadh v3, v1, v2
        code.push(enc_vu(0x0d, 4, 3, 2, 9)); // vmadm v4, v3, v2[1]
        code.push(enc_vu(0x15, 5, 4, 1, 5)); // vsubc v5, v4, v1[h1]
        code.push(enc_vu(0x20, 6, 5, 3, 15)); // vlt v6, v5, v3[7]
        code.push(enc_vu(0x26, 7, 6, 4, 2)); // vmrg v7, v6, v4[q0]
        code.push(enc_vu(0x1d, 8, 0, 0, 8)); // vsar v8, hi
        code.push((0x3a << 26) | (1 << 21) | (7 << 16) | (4 << 11)); // sqv v7, 0(r1) (wrapped!)
        code.push((0x09 << 26) | (2 << 21) | (2 << 16) | u32::from((-1i16) as u16)); // addiu r2, r2, -1
        let back_off = ((loop_idx as i32) - (code.len() as i32) - 1) as i16 as u16;
        code.push((0x05 << 26) | (2 << 21) | u32::from(back_off)); // bne r2, r0, loop
        code.push((0x09 << 26) | (1 << 21) | (1 << 16) | 3); // delay: addiu r1, r1, 3

        // Degenerate jump whose target is pc + 8 (taken == false edge case).
        let jump_pc = code.len();
        code.push((0x02 << 26) | ((0x1000 + ((jump_pc + 2) * 4) as u32) >> 2)); // j pc+8
        code.push((0x09 << 26) | (7 << 21) | (7 << 16) | 1); // delay: addiu r7, r7, 1

        // MTC0 re-arming pending-event path + JAL/JR subroutine call.
        code.push((0x10 << 26) | (0x04 << 21) | (0 << 16) | (4 << 11)); // mtc0 r0, c4 (SP_STATUS)
        let sub_idx = code.len() + 6;
        code.push((0x03 << 26) | ((0x1000 + (sub_idx * 4) as u32) >> 2)); // jal sub
        code.push((0x09 << 26) | (8 << 21) | (8 << 16) | 5); // delay: addiu r8, r8, 5
        // Jump to 0x1ff8 so branch at 0x1ffc wraps its delay slot to 0x1000.
        code.push((0x02 << 26) | ((0x1000 + ((IMEM_WORDS - 2) * 4) as u32) >> 2)); // j 0x1ff8
        code.push(0); // delay nop
        code.push(0x0000_000d); // unreachable padding
        code.push(0x0000_000d);
        assert_eq!(code.len(), sub_idx);
        code.push(enc_vu(0x30, 9, 0, 1, 8)); // vrcp v9[0], v1[0]
        code.push(enc_vu(0x32, 9, 0, 1, 9)); // vrcph v9[0], v1[1]
        code.push(enc_vu(0x31, 9, 0, 1, 10)); // vrcpl v9[0], v1[2]
        code.push((31 << 21) | 0x08); // jr r31
        code.push((0x09 << 26) | (9 << 21) | (9 << 16) | 11); // delay: addiu r9, r9, 11

        // Tail at 0x1ff8..0x1ffc: branch at 0x1ffc wraps its delay slot to 0x1000,
        // branching to `done_idx` where BREAK sits.
        let done_idx = code.len();
        code.push(0x0000_000d); // break
        words[..code.len()].copy_from_slice(&code);
        words[IMEM_WORDS - 2] = (0x09 << 26) | (10 << 16) | 42; // addiu r10, r0, 42
        words[IMEM_WORDS - 1] = (0x02 << 26) | ((0x1000 + (done_idx * 4) as u32) >> 2); // j done

        let imem = encode_imem_bytes(&words);
        let program = CachedImemProgram::from_be_bytes(&imem);

        // Reference full run via `run_imem`.
        let mut rdram_ref = vec![0u8; 0x100];
        let mut ref_machine = RspMachine::new(&mut rdram_ref);
        seed_test_dmem(&mut ref_machine);
        let ref_res = run_imem(&words, 0x1000, &mut ref_machine, 10_000);
        assert_eq!(ref_res.reason, RspExitReason::Broke);

        // Full-budget `run_cached_imem` must match bit-for-bit.
        let mut rdram_fast = vec![0u8; 0x100];
        let mut fast_machine = RspMachine::new(&mut rdram_fast);
        seed_test_dmem(&mut fast_machine);
        let fast_res = run_cached_imem(&program, 0x1000, &mut fast_machine, 10_000);
        assert_eq!(fast_res, ref_res, "full-budget run_cached_imem result mismatch");
        assert_machines_bit_exact(&mut fast_machine, &mut ref_machine, "full-budget");

        // Exact suspend/resume parity at EVERY budget cut in 1..=25 (plus primes),
        // comparing after every single chunk against `run_imem` at the exact same cut.
        for budget in (1u64..=25).chain([31, 47, 64]) {
            let mut rdram_a = vec![0u8; 0x100];
            let mut rdram_b = vec![0u8; 0x100];
            let mut m_ref = RspMachine::new(&mut rdram_a);
            let mut m_fast = RspMachine::new(&mut rdram_b);
            seed_test_dmem(&mut m_ref);
            seed_test_dmem(&mut m_fast);
            let mut pc_ref = 0x1000u32;
            let mut pc_fast = 0x1000u32;
            let mut total_steps = 0u64;
            let mut total_cycles = 0u64;

            for chunk in 0..500usize {
                let r_ref = run_imem(&words, pc_ref, &mut m_ref, budget);
                let r_fast = run_cached_imem(&program, pc_fast, &mut m_fast, budget);
                assert_eq!(
                    r_fast, r_ref,
                    "budget={budget} chunk={chunk} result mismatch"
                );
                assert_machines_bit_exact(
                    &mut m_fast,
                    &mut m_ref,
                    &format!("budget={budget} chunk={chunk}"),
                );
                total_steps += r_fast.steps;
                total_cycles += r_fast.rsp_cycles;
                pc_ref = r_ref.pc;
                pc_fast = r_fast.pc;
                if r_fast.reason != RspExitReason::StepLimit {
                    assert_eq!(r_fast.reason, RspExitReason::Broke);
                    assert_eq!(total_steps, ref_res.steps, "budget={budget} total steps");
                    assert_eq!(total_cycles, ref_res.rsp_cycles, "budget={budget} total cycles");
                    break;
                }
            }
            assert_machines_bit_exact(
                &mut m_fast,
                &mut ref_machine,
                &format!("budget={budget} final state"),
            );
        }

        // Single-step mode (`SP_STATUS_SINGLE_STEP`) forces `resume_delay` across cuts.
        let mut rdram_ss_ref = vec![0u8; 0x100];
        let mut rdram_ss_fast = vec![0u8; 0x100];
        let mut ss_ref = RspMachine::new(&mut rdram_ss_ref);
        let mut ss_fast = RspMachine::new(&mut rdram_ss_fast);
        seed_test_dmem(&mut ss_ref);
        seed_test_dmem(&mut ss_fast);
        ss_ref.set_sp_status_raw(fn64_runtime::SP_STATUS_SINGLE_STEP);
        ss_fast.set_sp_status_raw(fn64_runtime::SP_STATUS_SINGLE_STEP);
        let mut pc_a = 0x1000u32;
        let mut pc_b = 0x1000u32;
        for step in 0..500usize {
            let ra = run_imem(&words, pc_a, &mut ss_ref, 1);
            let rb = run_cached_imem(&program, pc_b, &mut ss_fast, 1);
            assert_eq!(rb, ra, "single-step step={step} result mismatch");
            assert_machines_bit_exact(
                &mut ss_fast,
                &mut ss_ref,
                &format!("single-step step={step}"),
            );
            pc_a = ra.pc;
            pc_b = rb.pc;
            if rb.reason != RspExitReason::StepLimit {
                assert_eq!(rb.reason, RspExitReason::Broke);
                break;
            }
        }
    }

    #[test]
    fn checkpointed_slice_stops_at_exit_and_poll_checkpoints_bit_exactly() {
        // Program:
        //   0: addiu r1, r0, 3
        //   1: mfc0 r2, c4 (SP_STATUS)   <- Exit checkpoint (branches to BREAK on SIG0)
        //   2: andi r2, r2, 0x80
        //   3: bne  r2, r0, +3           -> word 7 (BREAK)
        //   4: nop
        //   5: j    8                    -> poll loop
        //   6: nop                       (delay slot for j 8)
        //   7: break
        //   8: mfc0 r3, c4 (SP_STATUS)   <- Poll checkpoint (spins waiting for SIG1)
        //   9: andi r3, r3, 0x100
        //  10: beq  r3, r0, -3           -> word 8
        //  11: nop
        //  12: break
        let mut words = vec![0u32; IMEM_WORDS];
        words[0] = (0x09 << 26) | (1 << 16) | 3;
        words[1] = (0x10 << 26) | (2 << 16) | (4 << 11);
        words[2] = (0x0c << 26) | (2 << 21) | (2 << 16) | 0x80;
        words[3] = (0x05 << 26) | (2 << 21) | 3;
        words[4] = 0;
        words[5] = (0x02 << 26) | ((0x1000 + 8 * 4) >> 2);
        words[6] = 0;
        words[7] = 0x0000_000d;
        words[8] = (0x10 << 26) | (3 << 16) | (4 << 11);
        words[9] = (0x0c << 26) | (3 << 21) | (3 << 16) | 0x100;
        words[10] = (0x04 << 26) | (3 << 21) | u32::from((-3i16) as u16);
        words[11] = 0;
        words[12] = 0x0000_000d;

        let imem = encode_imem_bytes(&words);
        let program = CachedImemProgram::from_be_bytes(&imem);
        assert!(program.has_status_checkpoints());

        let mut rdram = vec![0u8; 0x100];
        let mut machine = RspMachine::new(&mut rdram);

        // First slice stops cleanly at Exit checkpoint (word 1, PC 0x1004) after 1 step.
        let (r1, stop1) = program.run_checkpointed_slice(0x1000, &mut machine, 100, 0);
        assert_eq!(r1.reason, RspExitReason::StepLimit);
        assert_eq!(r1.pc, 0x1004);
        assert_eq!(r1.steps, 1);
        assert_eq!(stop1, RspCheckpointStop::Checkpoint);

        // Re-entering at word 1 (ran == 0) advances past Exit checkpoint and detects Poll at word 8.
        let (r2, stop2) = program.run_checkpointed_slice(r1.pc, &mut machine, 100, 0);
        assert_eq!(r2.reason, RspExitReason::StepLimit);
        assert!(
            matches!(stop2, RspCheckpointStop::Poll(_)),
            "expected Poll spin detection at word 8, got {stop2:?}"
        );

        // Setting SIG1 releases the poll loop cleanly to BREAK.
        machine.set_sp_status_raw(0x100);
        let (r3, stop3) = program.run_checkpointed_slice(r2.pc, &mut machine, 100, 0);
        assert_eq!(r3.reason, RspExitReason::Broke);
        assert!(!matches!(stop3, RspCheckpointStop::Poll(_)));
    }

    #[test]
    fn checkpointed_slice_suspends_after_signal_write_standalone_and_delay_slot() {
        // Program with an Exit checkpoint at word 0..4, a no-op MTC0 zero, SP_STATUS
        // (must not suspend), a standalone MTC0 SP_STATUS (CLR_SIG7 = 0x0080_0000),
        // and a branch delay-slot MTC0 SP_STATUS (CLR_SIG4 | SET_SIG3 = 0x0003_0000).
        let mut words = vec![0u32; IMEM_WORDS];
        words[0] = 0x4008_2000; // mfc0 r8, SP_STATUS (Exit checkpoint)
        words[1] = 0x3108_4000; // andi r8, r8, 0x4000
        words[2] = 0x1500_0002; // bne r8, zero, +2 (-> word 5)
        words[3] = 0x3c04_0080; // lui r4, 0x0080 (CLR_SIG7)
        words[4] = 0x0000_000d; // break
        words[5] = 0x4080_2000; // mtc0 zero, SP_STATUS (no-op: must NOT stop)
        words[6] = 0x4084_2000; // mtc0 r4, SP_STATUS (standalone signal write)
        words[7] = 0x3c05_0003; // lui r5, 0x0003 (CLR_SIG4 | SET_SIG3)
        words[8] = 0x0800_040a; // j 0x1028 (word 10)
        words[9] = 0x4085_2000; // mtc0 r5, SP_STATUS (delay-slot signal write)
        words[10] = 0x0000_000d; // break

        let imem = encode_imem_bytes(&words);
        let program = CachedImemProgram::from_be_bytes(&imem);
        assert!(program.has_status_checkpoints());

        let mut rdram = vec![0u8; 0x100];
        let mut machine = RspMachine::new(&mut rdram);
        machine.set_sp_status_raw(0x4000);
        machine.capture_signal_writes();

        // Runs words 0..6 (skipping no-op mtc0 at word 5) and stops right after word 6.
        let (r1, stop1) = program.run_checkpointed_slice(0x1000, &mut machine, 100, 0);
        assert_eq!(r1.reason, RspExitReason::StepLimit);
        assert_eq!(r1.pc, 0x101c);
        assert_eq!(stop1, RspCheckpointStop::Checkpoint);
        let writes1 = machine.take_signal_writes();
        assert_eq!(writes1.len(), 1);
        assert_eq!(writes1[0].command, 0x0080_0000);

        // Next slice runs word 7 + j/delay-slot mtc0 at words 8..9 and stops at word 10.
        machine.capture_signal_writes();
        let (r2, stop2) = program.run_checkpointed_slice(r1.pc, &mut machine, 100, 0);
        assert_eq!(r2.reason, RspExitReason::StepLimit);
        assert_eq!(r2.pc, 0x1028);
        assert_eq!(stop2, RspCheckpointStop::Checkpoint);
        let writes2 = machine.take_signal_writes();
        assert_eq!(writes2.len(), 1);
        assert_eq!(writes2[0].command, 0x0003_0000);

        // Final slice executes BREAK cleanly.
        machine.capture_signal_writes();
        let (r3, _) = program.run_checkpointed_slice(r2.pc, &mut machine, 100, 0);
        assert_eq!(r3.reason, RspExitReason::Broke);
    }

    #[test]
    fn imem_cache_generation_hint_recompiles_on_same_generation_mutation() {
        let mut words = vec![0u32; IMEM_WORDS];
        words[0] = (0x09 << 26) | (1 << 16) | 7;
        words[1] = 0x0000_000d;
        let imem_a = encode_imem_bytes(&words);

        let mut cache = ImemProgramCache::new();
        let (p1, _) = cache.get_or_compile_with_generation(&imem_a, 42);
        let (p2, _) = cache.get_or_compile_with_generation(&imem_a, 42);
        assert!(std::sync::Arc::ptr_eq(&p1, &p2), "same bytes + gen must hit");
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 1);

        // Same bytes with bumped generation still hits and updates hint.
        let (p3, _) = cache.get_or_compile_with_generation(&imem_a, 43);
        assert!(std::sync::Arc::ptr_eq(&p1, &p3), "same bytes + new gen must hit");
        assert_eq!(cache.hits(), 2);

        // 1-byte mutation at the EXACT SAME generation 43 (save-state restore edge case)
        // MUST NOT alias the stale program.
        let mut imem_b = imem_a;
        imem_b[3] ^= 0x01;
        let (p4, _) = cache.get_or_compile_with_generation(&imem_b, 43);
        assert!(
            !std::sync::Arc::ptr_eq(&p1, &p4),
            "same-generation byte mutation must recompile"
        );
        assert_eq!(cache.misses(), 2);
        assert_eq!(p4.raw_bytes(), &imem_b);
    }
}
