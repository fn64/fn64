//! RSP issue timing: how many RSP clock cycles an executed instruction stream
//! takes, from the documented pipeline rules (n64brew
//! `Reality_Signal_Processor/CPU_Pipeline`, sections "Dual-Issue", "Write
//! Latency", "Branches" and "Stores After Loads"):
//!
//! - every opcode issues in one cycle, and one scalar-unit (SU) instruction
//!   may issue together with one vector-unit (VU) instruction unless the
//!   second touches a vector register (or a CP2 control register, for
//!   `cfc2`/`ctc2`) the first writes;
//! - a branch delay slot never pairs, and the first instruction at a branch
//!   target pairs only when it is 8-byte aligned;
//! - a result is readable after [`ResultClass::latency`] cycles, and reading
//!   it sooner halts both pipes until it is ready;
//! - a store issued exactly two cycles after a load stalls one cycle
//!   (`mfc0`/`mtc0`/`mfc2`/`mtc2`/`cfc2`/`ctc2` count as both);
//! - a taken branch costs its delay slot plus one bubble cycle.
//!
//! A pair is chosen before stalls; a stall in either instruction delays both.
//!
//! Approximations:
//! - Every VU op counts as reading and writing VCO, VCC and VCE. The page
//!   gives this rule only for ops that touch a control register.
//! - The VRCP-family `de`-field conflict bug is not modeled.
//! - A not-taken branch has no bubble; the page leaves that case open.
//!
//! The RSP runs on the 62.5 MHz RCP clock (n64brew `Reality_Signal_Processor`),
//! two thirds of the 93.75 MHz master clock; [`rsp_cycles_to_master`] is the one
//! conversion. DMA, which the interpreter performs synchronously, is not
//! charged here.

use super::decode::{Instr, VLoadOp, VStoreOp};
use super::ops::{operand_shape, OperandRole};

/// Which issue pipe an instruction occupies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Scalar,
    Vector,
}

impl Unit {
    #[inline(always)]
    const fn other(self) -> Self {
        match self {
            Self::Scalar => Self::Vector,
            Self::Vector => Self::Scalar,
        }
    }
}

/// What an instruction's destination becomes readable after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultClass {
    /// Scalar ALU and link results.
    Alu,
    /// DMEM loads and the `mfc0`/`mfc2`/`cfc2` transfers.
    Load,
    /// VU results and vector-register writes by `lwc2`/`mtc2`.
    Vector,
}

impl ResultClass {
    /// Cycles from issue until a dependent instruction may issue.
    pub const fn latency(self) -> u64 {
        match self {
            Self::Alu => 1,
            Self::Load => 3,
            Self::Vector => 4,
        }
    }
}

/// Registers an instruction reads or writes: GPRs (bit 0, `$zero`, is never
/// set), vector registers, and the CP2 control registers VCO/VCC/VCE.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegSet {
    /// GPRs in bits 0..32, vector registers in bits 32..64.
    regs: u64,
    ctl: u8,
}

impl RegSet {
    fn gpr(regs: &[u8]) -> Self {
        let gpr = regs.iter().fold(0u64, |mask, &r| mask | (1u64 << (r & 31)));
        Self { regs: gpr & !1, ctl: 0 }
    }

    fn vr(regs: &[u8]) -> Self {
        let vr = regs.iter().fold(0u64, |mask, &r| mask | (1u64 << (32 + (r & 31))));
        Self { regs: vr, ctl: 0 }
    }

    /// The group of eight registers a transposed `ltv`/`stv` touches.
    fn vr_group(first: u8) -> Self {
        Self { regs: 0xffu64 << (32 + (first & 0x18)), ctl: 0 }
    }

    fn ctl(index: u8) -> Self {
        Self { regs: 0, ctl: 1 << (index & 3).min(2) }
    }

    fn union(self, other: Self) -> Self {
        Self { regs: self.regs | other.regs, ctl: self.ctl | other.ctl }
    }

    fn intersects(self, other: Self) -> bool {
        (self.regs & other.regs) | u64::from(self.ctl & other.ctl) != 0
    }
}

/// Issue-relevant facts about one decoded instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpTiming {
    pub unit: Unit,
    pub reads: RegSet,
    pub writes: RegSet,
    pub result: ResultClass,
    pub load: bool,
    pub store: bool,
    pub branch: bool,
}

/// Compact 24-byte equivalent of [`OpTiming`] for hot interpreter tables.
/// Keeps `reads.regs` and `writes.regs` unboxed alongside a 16-bit metadata
/// bitfield so 1,024 entries occupy 24 KiB instead of 40 KiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FastOpTiming {
    reads_regs: u64,
    writes_regs: u64,
    /// Bit layout:
    /// - bit 0: unit (0 = Scalar, 1 = Vector)
    /// - bits 1..3: result class (0 = Alu, 1 = Load, 2 = Vector)
    /// - bit 3: load
    /// - bit 4: store
    /// - bit 5: branch
    /// - bits 6..9: reads_ctl (3 bits)
    /// - bits 9..12: writes_ctl (3 bits)
    meta: u16,
}

impl FastOpTiming {
    const UNIT_VECTOR: u16 = 1 << 0;
    /// Set for `ResultClass::Load` and `ResultClass::Vector` (non-ALU writes
    /// that keep `busy[1]` and `busy[2]` occupied).
    const RESULT_NON_ALU: u16 = 1 << 1;
    /// Set only for `ResultClass::Vector` (writes that also occupy `busy[3]`).
    const RESULT_VECTOR: u16 = 1 << 2;
    const LOAD: u16 = 1 << 3;
    const STORE: u16 = 1 << 4;
    const BRANCH: u16 = 1 << 5;
    /// Precomputed `reads.ctl | writes.ctl` (3 bits) for pairing checks.
    const TOUCHED_CTL_SHIFT: u16 = 6;
    const WRITES_CTL_SHIFT: u16 = 9;

    #[inline]
    pub(crate) const fn from_timing(op: &OpTiming) -> Self {
        let unit = match op.unit {
            Unit::Scalar => 0,
            Unit::Vector => Self::UNIT_VECTOR,
        };
        let result = match op.result {
            ResultClass::Alu => 0u16,
            ResultClass::Load => Self::RESULT_NON_ALU,
            ResultClass::Vector => Self::RESULT_NON_ALU | Self::RESULT_VECTOR,
        };
        let load = if op.load { Self::LOAD } else { 0 };
        let store = if op.store { Self::STORE } else { 0 };
        let branch = if op.branch { Self::BRANCH } else { 0 };
        let touched_ctl = (((op.reads.ctl | op.writes.ctl) & 0b111) as u16) << Self::TOUCHED_CTL_SHIFT;
        let writes_ctl = ((op.writes.ctl & 0b111) as u16) << Self::WRITES_CTL_SHIFT;
        Self {
            reads_regs: op.reads.regs,
            writes_regs: op.writes.regs,
            meta: unit | result | load | store | branch | touched_ctl | writes_ctl,
        }
    }

    #[inline(always)]
    pub(crate) const fn unit(&self) -> Unit {
        if self.meta & Self::UNIT_VECTOR != 0 {
            Unit::Vector
        } else {
            Unit::Scalar
        }
    }

    #[inline(always)]
    const fn is_load(&self) -> bool {
        self.meta & Self::LOAD != 0
    }

    #[inline(always)]
    const fn is_store(&self) -> bool {
        self.meta & Self::STORE != 0
    }

    #[inline(always)]
    const fn is_branch(&self) -> bool {
        self.meta & Self::BRANCH != 0
    }

    #[inline(always)]
    const fn touched_ctl(&self) -> u8 {
        ((self.meta >> Self::TOUCHED_CTL_SHIFT) & 0b111) as u8
    }

    #[inline(always)]
    const fn writes_ctl(&self) -> u8 {
        ((self.meta >> Self::WRITES_CTL_SHIFT) & 0b111) as u8
    }

    #[inline(always)]
    const fn writes(&self) -> RegSet {
        RegSet {
            regs: self.writes_regs,
            ctl: self.writes_ctl(),
        }
    }

    #[inline(always)]
    const fn touched(&self) -> RegSet {
        RegSet {
            regs: self.reads_regs | self.writes_regs,
            ctl: self.touched_ctl(),
        }
    }
}

/// Translation-invariant snapshot of the pipeline scoreboard state (everything
/// except the absolute `next_issue` cycle origin). Because `RspPipeline`
/// transitions depend only on this relative state and `(op, pc & 4, slot)`,
/// any instruction sequence whose entry state equals `expected` can advance
/// directly to `end` in O(1) with bit-exact cycle and hazard parity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RelativePipelineState {
    busy: [u64; MAX_LATENCY],
    open_writes_regs: u64,
    /// Packed bytes: `[open_writes_ctl, load_hazard_rel, pairs_with_code, at_branch_target]`.
    packed: u32,
}

impl RelativePipelineState {
    const ZERO: Self = Self {
        busy: [0; MAX_LATENCY],
        open_writes_regs: 0,
        packed: 0,
    };

    #[inline(always)]
    fn pack(
        open_writes_ctl: u8,
        load_hazard_rel: u8,
        pairs_with: Option<Unit>,
        at_branch_target: bool,
    ) -> u32 {
        let pw = match pairs_with {
            None => 0u8,
            Some(Unit::Scalar) => 1u8,
            Some(Unit::Vector) => 2u8,
        };
        u32::from_le_bytes([
            open_writes_ctl,
            load_hazard_rel,
            pw,
            u8::from(at_branch_target),
        ])
    }

    #[inline(always)]
    fn unpack_fields(self) -> (u8, u8, Option<Unit>, bool) {
        let [ctl, lh, pw, abt] = self.packed.to_le_bytes();
        let pairs_with = match pw {
            1 => Some(Unit::Scalar),
            2 => Some(Unit::Vector),
            _ => None,
        };
        (ctl, lh, pairs_with, abt != 0)
    }
}

/// Small 2-way set-associative per-image memo table mapping
/// `(block_key, entry RelativePipelineState) -> (delta_cycles, end RelativePipelineState)`.
/// Every entry is populated from executing the exact [`RspPipeline`] transition
/// on a miss, guaranteeing 100% bit-exact cycle and hazard parity while turning
/// repeated basic blocks into a single O(1) scoreboard update.
const MEMO_SETS: usize = 256;

#[derive(Clone, Copy, Debug)]
struct PipeMemoEntry {
    key: u32,
    delta_cycles: u32,
    expected: RelativePipelineState,
    end: RelativePipelineState,
}

impl PipeMemoEntry {
    const EMPTY: Self = Self {
        key: u32::MAX,
        delta_cycles: 0,
        expected: RelativePipelineState::ZERO,
        end: RelativePipelineState::ZERO,
    };
}

#[derive(Debug)]
pub(crate) struct PipeBlockMemo {
    sets: [[PipeMemoEntry; 2]; MEMO_SETS],
}

/// While only pure blocks execute, defer publishing their timing until
/// the next miss or observable boundary. No slot can be evicted on a hit.
#[derive(Default)]
pub(crate) struct IssueChain {
    last: usize,
    cycles: u64,
}

impl IssueChain {
    #[inline(always)]
    pub(crate) fn advance(&mut self, memo: &PipeBlockMemo, key: u32, pipe: &mut RspPipeline) -> bool {
        let idx = PipeBlockMemo::set_index(key);
        let set = &memo.sets[idx];
        let expected = if self.cycles != 0 {
            &memo.sets[self.last >> 1][self.last & 1].end
        } else {
            &pipe.snapshot_relative()
        };
        let way = if set[0].key == key && set[0].expected == *expected {
            0
        } else if set[1].key == key && set[1].expected == *expected {
            1
        } else {
            self.finish(memo, pipe);
            return false;
        };
        self.last = idx * 2 + way;
        self.cycles += u64::from(set[way].delta_cycles);
        true
    }

    #[inline(always)]
    pub(crate) fn finish(&mut self, memo: &PipeBlockMemo, pipe: &mut RspPipeline) {
        if self.cycles != 0 {
            let last = &memo.sets[self.last >> 1][self.last & 1];
            pipe.apply_relative(self.cycles, last.end);
            self.cycles = 0;
        }
    }
}

impl PipeBlockMemo {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            sets: [[PipeMemoEntry::EMPTY; 2]; MEMO_SETS],
        }
    }

    #[inline(always)]
    fn set_index(key: u32) -> usize {
        ((key as usize) ^ ((key as usize) >> 7)) & (MEMO_SETS - 1)
    }

    /// Look up `(key, cur)` in the 2-way set; on hit, advance `pipe` directly
    /// to the recorded end state and return `true`.
    #[inline(always)]
    pub(crate) fn lookup_and_apply(&mut self, key: u32, pipe: &mut RspPipeline) -> bool {
        let cur = pipe.snapshot_relative();
        let set = &mut self.sets[Self::set_index(key)];
        let w0 = &set[0];
        if w0.key == key && w0.expected == cur {
            pipe.apply_relative(u64::from(w0.delta_cycles), w0.end);
            return true;
        }
        let w1 = set[1];
        if w1.key == key && w1.expected == cur {
            pipe.apply_relative(u64::from(w1.delta_cycles), w1.end);
            // Promote to MRU way 0 so tight loop back-edges hit on the first check.
            set[1] = set[0];
            set[0] = w1;
            return true;
        }
        false
    }

    /// Record an observed exact transition into MRU way 0 (demoting way 0 to way 1).
    #[inline(never)]
    pub(crate) fn record(
        &mut self,
        key: u32,
        expected: RelativePipelineState,
        delta_cycles: u64,
        end: RelativePipelineState,
    ) {
        let Ok(delta_cycles) = u32::try_from(delta_cycles) else {
            return;
        };
        let set = &mut self.sets[Self::set_index(key)];
        set[1] = set[0];
        set[0] = PipeMemoEntry {
            key,
            delta_cycles,
            expected,
            end,
        };
    }
}

const ALL_CTL: RegSet = RegSet { regs: 0, ctl: 0b111 };

impl OpTiming {
    fn scalar(reads: RegSet, writes: RegSet, result: ResultClass) -> Self {
        Self { unit: Unit::Scalar, reads, writes, result, load: false, store: false, branch: false }
    }

    fn branch(reads: RegSet, writes: RegSet) -> Self {
        Self { branch: true, ..Self::scalar(reads, writes, ResultClass::Alu) }
    }

    fn transfer(reads: RegSet, writes: RegSet, result: ResultClass) -> Self {
        Self { load: true, store: true, ..Self::scalar(reads, writes, result) }
    }

    pub fn of(instr: &Instr) -> Self {
        use ResultClass::{Alu, Load, Vector};
        let none = RegSet::default();
        match *instr {
            Instr::Nop | Instr::Break | Instr::Unknown { .. } => Self::scalar(none, none, Alu),
            Instr::AluReg { rd, rs, rt, .. } => Self::scalar(RegSet::gpr(&[rs, rt]), RegSet::gpr(&[rd]), Alu),
            Instr::Shift { rd, rt, .. } => Self::scalar(RegSet::gpr(&[rt]), RegSet::gpr(&[rd]), Alu),
            Instr::ShiftVar { rd, rt, rs, .. } => {
                Self::scalar(RegSet::gpr(&[rs, rt]), RegSet::gpr(&[rd]), Alu)
            }
            Instr::AluImm { rt, rs, .. } => Self::scalar(RegSet::gpr(&[rs]), RegSet::gpr(&[rt]), Alu),
            Instr::Lui { rt, .. } => Self::scalar(none, RegSet::gpr(&[rt]), Alu),
            Instr::Load { rt, base, .. } => Self {
                load: true,
                ..Self::scalar(RegSet::gpr(&[base]), RegSet::gpr(&[rt]), Load)
            },
            Instr::Store { rt, base, .. } => Self {
                store: true,
                ..Self::scalar(RegSet::gpr(&[base, rt]), none, Alu)
            },
            Instr::Branch { rs, rt, .. } => Self::branch(RegSet::gpr(&[rs, rt]), none),
            Instr::BranchZ { rs, link, .. } => Self::branch(
                RegSet::gpr(&[rs]),
                if link.is_some() { RegSet::gpr(&[31]) } else { none },
            ),
            Instr::Jump { .. } => Self::branch(none, none),
            Instr::Jal { .. } => Self::branch(none, RegSet::gpr(&[31])),
            Instr::Jr { rs } => Self::branch(RegSet::gpr(&[rs]), none),
            Instr::Jalr { rd, rs, .. } => Self::branch(RegSet::gpr(&[rs]), RegSet::gpr(&[rd])),
            Instr::Mfc0 { rt, .. } => Self::transfer(none, RegSet::gpr(&[rt]), Load),
            Instr::Mtc0 { rt, .. } => Self::transfer(RegSet::gpr(&[rt]), none, Alu),
            Instr::Mfc2 { rt, vs, .. } => Self::transfer(RegSet::vr(&[vs]), RegSet::gpr(&[rt]), Load),
            Instr::Mtc2 { rt, vs, .. } => Self::transfer(RegSet::gpr(&[rt]), RegSet::vr(&[vs]), Vector),
            Instr::Cfc2 { rt, cd } => Self::transfer(RegSet::ctl(cd), RegSet::gpr(&[rt]), Load),
            Instr::Ctc2 { rt, cd } => Self::transfer(RegSet::gpr(&[rt]), RegSet::ctl(cd), Alu),
            Instr::VLoad { op, vt, base, .. } => Self {
                load: true,
                ..Self::scalar(
                    RegSet::gpr(&[base]),
                    if op == VLoadOp::Ltv { RegSet::vr_group(vt) } else { RegSet::vr(&[vt]) },
                    Vector,
                )
            },
            Instr::VStore { op, vt, base, .. } => Self {
                store: true,
                ..Self::scalar(
                    RegSet::gpr(&[base]).union(if op == VStoreOp::Stv {
                        RegSet::vr_group(vt)
                    } else {
                        RegSet::vr(&[vt])
                    }),
                    RegSet::default(),
                    Alu,
                )
            },
            Instr::Vu { op, vd, vs, vt, .. } => {
                let mut reads = RegSet::default();
                let mut writes = RegSet::default();
                for role in operand_shape(op).operands {
                    match role {
                        OperandRole::Vd => writes = writes.union(RegSet::vr(&[vd])),
                        OperandRole::Vs => reads = reads.union(RegSet::vr(&[vs])),
                        OperandRole::Vt => reads = reads.union(RegSet::vr(&[vt])),
                        OperandRole::None | OperandRole::De | OperandRole::VsIndex => {}
                    }
                }
                // VU ops may read and write VCO/VCC/VCE; only pairing with
                // cfc2/ctc2 depends on that.
                Self {
                    unit: Unit::Vector,
                    reads: reads.union(ALL_CTL),
                    writes: writes.union(ALL_CTL),
                    result: Vector,
                    load: false,
                    store: false,
                    branch: false,
                }
            }
        }
    }
}

/// Where an instruction sits relative to control flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Sequential,
    /// A branch's delay slot; `taken` adds the bubble after it.
    Delay { taken: bool },
}

/// The longest result latency, [`ResultClass::Vector`].
const MAX_LATENCY: usize = 4;

/// Scoreboard over an executed instruction stream. The cycle count starts at
/// zero for each fresh pipeline; hazards carry across calls on one machine.
///
/// `busy[k]` holds the registers whose result is readable only after cycle
/// `next_issue - 1 + k`. The sets are nested, so how many of them an operand
/// set meets is how long it must wait.
///
/// Stalls and pairs follow the data dependencies of the microcode, which a
/// branch predictor cannot learn, so the update selects instead of branching.
#[derive(Clone, Debug)]
pub struct RspPipeline {
    next_issue: u64,
    busy: [u64; MAX_LATENCY],
    /// Cycle at which a store stalls behind the last load; `u64::MAX` before
    /// any load.
    load_hazard: u64,
    /// The only unit that can still pair with the last instruction, which
    /// issued at `next_issue - 1` and wrote `open_writes`.
    pairs_with: Option<Unit>,
    open_writes: RegSet,
    at_branch_target: bool,
}

impl Default for RspPipeline {
    fn default() -> Self {
        Self {
            next_issue: 0,
            busy: [0; MAX_LATENCY],
            load_hazard: u64::MAX,
            pairs_with: None,
            open_writes: RegSet::default(),
            at_branch_target: false,
        }
    }
}

impl RspPipeline {
    /// RSP cycles elapsed: the first cycle at which another instruction could
    /// issue.
    pub const fn cycles(&self) -> u64 {
        self.next_issue
    }

    /// Account one executed instruction at `pc`.
    pub fn issue(&mut self, op: &OpTiming, pc: u32, slot: Slot) {
        self.issue_resolving_previous(op, pc, slot);
    }

    /// The bubble following a taken delay slot is outside its issue cycle.
    pub(crate) fn last_issue_end(&self) -> u64 {
        self.next_issue - u64::from(self.at_branch_target)
    }

    /// Return the previous instruction's final end of issue. A second
    /// instruction that pairs can stall both units after the first issued
    /// provisionally. An independent stall cannot move the previous end.
    #[inline(always)]
    pub(crate) fn issue_resolving_previous(&mut self, op: &OpTiming, pc: u32, slot: Slot) -> u64 {
        let previous = self.last_issue_end();
        let unpairable = matches!(slot, Slot::Delay { .. }) | op.branch;
        let touched = op.reads.union(op.writes);
        let paired = (self.pairs_with == Some(op.unit))
            & !unpairable
            & !self.open_writes.intersects(touched);
        // `busy[3] ⊆ busy[2] ⊆ busy[1] ⊆ busy[0]` is an invariant, so a
        // zero intersection with `busy[0]` guarantees zero RAW wait.
        let reads = op.reads.regs;
        let operands = if self.busy[0] & reads == 0 {
            0
        } else {
            1 + u64::from(self.busy[1] & reads != 0)
                + u64::from(self.busy[2] & reads != 0)
                + u64::from(self.busy[3] & reads != 0)
        };
        let mut wait = operands.max(u64::from(!paired));
        if op.store && self.load_hazard == self.next_issue + wait - 1 {
            wait += 1;
        }
        let cycle = self.next_issue + wait - 1;
        self.next_issue = cycle + 1;
        if op.load {
            self.load_hazard = cycle + 2;
        }

        let busy = match wait {
            0 => self.busy,
            1 => [self.busy[1], self.busy[2], self.busy[3], 0],
            2 => [self.busy[2], self.busy[3], 0, 0],
            3 => [self.busy[3], 0, 0, 0],
            _ => [0, 0, 0, 0],
        };
        let w = op.writes.regs;
        self.busy = if w == 0 {
            busy
        } else {
            let nw = !w;
            match op.result {
                ResultClass::Alu => [busy[0] | w, busy[1] & nw, busy[2] & nw, busy[3] & nw],
                ResultClass::Load => [busy[0] | w, busy[1] | w, busy[2] | w, busy[3] & nw],
                ResultClass::Vector => [busy[0] | w, busy[1] | w, busy[2] | w, busy[3] | w],
            }
        };
        let pairable = !paired & !unpairable & !(self.at_branch_target & (pc & 4 != 0));
        self.pairs_with = if pairable { Some(op.unit.other()) } else { None };
        self.open_writes = op.writes;
        self.at_branch_target = false;
        if let Slot::Delay { taken: true } = slot {
            self.next_issue += 1;
            self.busy = [self.busy[1], self.busy[2], self.busy[3], 0];
            self.at_branch_target = true;
        }
        if paired { cycle + 1 } else { previous }
    }

    /// Branchless barrel-shift of `busy[0..4]` by `wait` cycles (`0..=4`), then
    /// apply register writes according to `FastOpTiming`'s latency class bits.
    /// Uses bitmasks rather than `if` so LLVM emits zero branches on arm64/x86_64.
    #[inline(always)]
    fn advance_busy_branchless(busy: [u64; MAX_LATENCY], wait: u64, op: &FastOpTiming) -> [u64; MAX_LATENCY] {
        let m1 = 0u64.wrapping_sub(wait & 1);
        let a0 = (busy[0] & !m1) | (busy[1] & m1);
        let a1 = (busy[1] & !m1) | (busy[2] & m1);
        let a2 = (busy[2] & !m1) | (busy[3] & m1);
        let a3 = busy[3] & !m1;

        let m2 = 0u64.wrapping_sub((wait >> 1) & 1);
        let b0 = (a0 & !m2) | (a2 & m2);
        let b1 = (a1 & !m2) | (a3 & m2);
        let b2 = a2 & !m2;
        let b3 = a3 & !m2;

        let nz = 0u64.wrapping_sub(u64::from(wait < 4));
        let c0 = b0 & nz;
        let c1 = b1 & nz;
        let c2 = b2 & nz;
        let c3 = b3 & nz;

        let w = op.writes_regs;
        let nw = !w;
        let non_alu = 0u64.wrapping_sub(u64::from((op.meta & FastOpTiming::RESULT_NON_ALU) != 0));
        let is_vec = 0u64.wrapping_sub(u64::from((op.meta & FastOpTiming::RESULT_VECTOR) != 0));
        let w12 = w & non_alu;
        let w3 = w & is_vec;
        [
            c0 | w,
            (c1 & nw) | w12,
            (c2 & nw) | w12,
            (c3 & nw) | w3,
        ]
    }

    /// Account a contiguous slice of sequential, non-branch instructions while
    /// keeping the entire scoreboard in CPU registers (zero per-op stores to
    /// `self` and zero aliasing with instruction execution).
    #[inline(always)]
    pub(crate) fn issue_fast_slice(&mut self, timings: &[FastOpTiming], mut pc: u32) {
        let mut next_issue = self.next_issue;
        let mut busy = self.busy;
        let mut load_hazard = self.load_hazard;
        let mut pairs_with = self.pairs_with;
        let mut open_writes = self.open_writes;
        let mut at_branch_target = self.at_branch_target;

        for op in timings {
            debug_assert!(!op.is_branch());
            let unit = op.unit();
            let paired = (pairs_with == Some(unit)) & !open_writes.intersects(op.touched());
            let reads = op.reads_regs;
            let operands = u64::from(busy[0] & reads != 0)
                + u64::from(busy[1] & reads != 0)
                + u64::from(busy[2] & reads != 0)
                + u64::from(busy[3] & reads != 0);
            let mut wait = operands.max(u64::from(!paired));
            wait += u64::from(op.is_store() & (load_hazard == next_issue + wait - 1));
            let cycle = next_issue + wait - 1;
            next_issue = cycle + 1;
            load_hazard = if op.is_load() { cycle + 2 } else { load_hazard };
            busy = Self::advance_busy_branchless(busy, wait, op);
            let pairable = !paired & !(at_branch_target & (pc & 4 != 0));
            pairs_with = if pairable { Some(unit.other()) } else { None };
            open_writes = op.writes();
            at_branch_target = false;
            pc = pc.wrapping_add(4);
        }

        self.next_issue = next_issue;
        self.busy = busy;
        self.load_hazard = load_hazard;
        self.pairs_with = pairs_with;
        self.open_writes = open_writes;
        self.at_branch_target = at_branch_target;
    }

    /// Branchless equivalent to [`Self::issue_resolving_previous`] over [`FastOpTiming`].
    #[inline(always)]
    pub(crate) fn issue_fast_resolving_previous(
        &mut self,
        op: &FastOpTiming,
        pc: u32,
        slot: Slot,
    ) -> u64 {
        let previous = self.last_issue_end();
        let unpairable = matches!(slot, Slot::Delay { .. }) | op.is_branch();
        let unit = op.unit();
        let paired = (self.pairs_with == Some(unit))
            & !unpairable
            & !self.open_writes.intersects(op.touched());
        let reads = op.reads_regs;
        let operands = u64::from(self.busy[0] & reads != 0)
            + u64::from(self.busy[1] & reads != 0)
            + u64::from(self.busy[2] & reads != 0)
            + u64::from(self.busy[3] & reads != 0);
        let mut wait = operands.max(u64::from(!paired));
        wait += u64::from(op.is_store() & (self.load_hazard == self.next_issue + wait - 1));
        let cycle = self.next_issue + wait - 1;
        self.next_issue = cycle + 1;
        self.load_hazard = if op.is_load() { cycle + 2 } else { self.load_hazard };
        self.busy = Self::advance_busy_branchless(self.busy, wait, op);
        let pairable = !paired & !unpairable & !(self.at_branch_target & (pc & 4 != 0));
        self.pairs_with = if pairable { Some(unit.other()) } else { None };
        self.open_writes = op.writes();
        self.at_branch_target = false;
        if let Slot::Delay { taken: true } = slot {
            self.next_issue += 1;
            self.busy = [self.busy[1], self.busy[2], self.busy[3], 0];
            self.at_branch_target = true;
        }
        if paired { cycle + 1 } else { previous }
    }

    #[inline(always)]
    fn relative_load_hazard(&self) -> u8 {
        if self.next_issue == 0 {
            return 0;
        }
        let diff = self
            .load_hazard
            .wrapping_sub(self.next_issue)
            .wrapping_add(1);
        if diff <= 2 {
            (diff as u8) + 1
        } else {
            0
        }
    }

    #[inline(always)]
    pub(crate) fn snapshot_relative(&self) -> RelativePipelineState {
        RelativePipelineState {
            busy: self.busy,
            open_writes_regs: self.open_writes.regs,
            packed: RelativePipelineState::pack(
                self.open_writes.ctl,
                self.relative_load_hazard(),
                self.pairs_with,
                self.at_branch_target,
            ),
        }
    }

    #[inline(always)]
    pub(crate) fn apply_relative(&mut self, delta_cycles: u64, end: RelativePipelineState) {
        let (ctl, lh, pairs_with, at_branch_target) = end.unpack_fields();
        self.next_issue += delta_cycles;
        self.busy = end.busy;
        self.load_hazard = if lh != 0 {
            self.next_issue
                .wrapping_add(u64::from(lh))
                .wrapping_sub(2)
        } else {
            u64::MAX
        };
        self.pairs_with = pairs_with;
        self.open_writes = RegSet {
            regs: end.open_writes_regs,
            ctl,
        };
        self.at_branch_target = at_branch_target;
    }
}

/// Master (93.75 MHz) cycles covering `rsp_cycles` RCP (62.5 MHz) cycles,
/// rounded up so any work takes at least one master cycle.
pub const fn rsp_cycles_to_master(rsp_cycles: u64) -> u64 {
    let master = rsp_cycles.saturating_mul(3).div_ceil(2);
    if master == 0 {
        1
    } else {
        master
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsp::decode::decode;

    fn run(words: &[(u32, Slot)]) -> u64 {
        let mut pipe = RspPipeline::default();
        for (i, &(word, slot)) in words.iter().enumerate() {
            let pc = 0x1000 + 4 * i as u32;
            pipe.issue(&OpTiming::of(&decode(word, pc)), pc, slot);
        }
        pipe.cycles()
    }

    use Slot::Sequential as S;

    // Encodings: lw $2,0($1) = 0x8c220000; sll $3,$2,1 = 0x00021840;
    // addiu $4,$0,1 = 0x24040001; vaddc $v1,$v2,$v3 = 0x4a031054;
    // vlt $v4,$v1,$v5 = 0x4a050920; vadd $v6,$v7,$v8 = 0x4a083990;
    // sw $4,0($1) = 0xac240000; j 0x1010 = 0x08000404; nop = 0.

    #[test]
    fn only_a_paired_stall_retimes_the_previous_instruction() {
        let previous_ends = |words: [u32; 4]| {
            let mut pipe = RspPipeline::default();
            let mut ends = [0; 4];
            for (i, word) in words.into_iter().enumerate() {
                let pc = 0x1000 + 4 * i as u32;
                let timing = OpTiming::of(&decode(word, pc));
                ends[i] = pipe.issue_resolving_previous(&timing, pc, S);
            }
            (ends, pipe.cycles())
        };
        // MTC0 + VLT wait for VADDC. An unpaired dependent SLL only
        // stalls itself, even when the preceding MTC0 could open a pair.
        assert_eq!(
            previous_ends([0x24034000, 0x4a031054, 0x40832000, 0x4a050920]),
            ([0, 1, 1, 5], 5)
        );
        assert_eq!(
            previous_ends([0, 0x8c220000, 0x40832000, 0x00021840]),
            ([0, 1, 2, 3], 5)
        );
    }

    #[test]
    fn independent_scalar_ops_take_one_cycle_each() {
        assert_eq!(run(&[(0x24040001, S), (0x24040001, S), (0x24040001, S)]), 3);
    }

    #[test]
    fn a_load_result_is_three_cycles_away() {
        // n64brew: lw then a dependent sll stalls two cycles.
        assert_eq!(run(&[(0x8c220000, S), (0x00021840, S)]), 4);
    }

    #[test]
    fn a_vector_result_is_four_cycles_away() {
        // n64brew: vsubc/vaddc then a dependent vlt stalls three cycles.
        assert_eq!(run(&[(0x4a031054, S), (0x4a050920, S)]), 5);
    }

    #[test]
    fn an_independent_scalar_and_vector_pair_issue_together() {
        assert_eq!(run(&[(0x24040001, S), (0x4a083990, S)]), 1);
        assert_eq!(run(&[(0x4a083990, S), (0x24040001, S)]), 1);
        assert_eq!(run(&[(0x4a083990, S), (0x4a031054, S)]), 2, "two VU ops never pair");
    }

    #[test]
    fn a_store_two_cycles_after_a_load_stalls() {
        assert_eq!(run(&[(0x8c220000, S), (0x24040001, S), (0xac240000, S)]), 4);
        assert_eq!(run(&[(0x8c220000, S), (0xac240000, S)]), 2);
    }

    #[test]
    fn a_taken_branch_costs_its_delay_slot_and_a_bubble() {
        assert_eq!(run(&[(0x08000404, S), (0, Slot::Delay { taken: true })]), 3);
        assert_eq!(run(&[(0x08000404, S), (0, Slot::Delay { taken: false })]), 2);
    }

    #[test]
    fn a_delay_slot_never_pairs() {
        assert_eq!(run(&[(0x08000404, S), (0x4a083990, Slot::Delay { taken: false })]), 2);
    }

    // The worked examples on n64brew `Reality_Signal_Processor/CPU_Pipeline`
    // (oldid 5618), encoded with the helpers below. Each expectation is the
    // cycle after the last instruction issues, from the page's cycle numbers.
    mod n64brew {
        use super::*;

        const T0: u32 = 8;
        const T1: u32 = 9;
        const T2: u32 = 10;
        const T3: u32 = 11;
        const T8: u32 = 24;
        const S0: u32 = 16;
        const S1: u32 = 17;
        const A0: u32 = 4;
        const V0: u32 = 2;
        const SP_STATUS: u32 = 4;
        const VCO: u32 = 0;
        const VCC: u32 = 1;

        fn imm(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
            (op << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
        }
        fn special(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
            (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
        }
        fn andi(rt: u32, rs: u32, k: u16) -> u32 { imm(0x0c, rs, rt, k) }
        fn addi(rt: u32, rs: u32, k: u16) -> u32 { imm(0x08, rs, rt, k) }
        fn addiu(rt: u32, rs: u32, k: u16) -> u32 { imm(0x09, rs, rt, k) }
        fn lw(rt: u32, base: u32) -> u32 { imm(0x23, base, rt, 0) }
        fn sw(rt: u32, base: u32, off: u16) -> u32 { imm(0x2b, base, rt, off) }
        fn bnez(rs: u32, off: u16) -> u32 { imm(0x05, rs, 0, off) }
        fn add(rd: u32, rs: u32, rt: u32) -> u32 { special(rs, rt, rd, 0, 0x20) }
        fn sll(rd: u32, rt: u32, sa: u32) -> u32 { special(0, rt, rd, sa, 0x00) }
        fn cop(op: u32, sub: u32, rt: u32, rd: u32, e: u32) -> u32 {
            (op << 26) | (sub << 21) | (rt << 16) | (rd << 11) | (e << 7)
        }
        fn mfc0(rt: u32, rd: u32) -> u32 { cop(0x10, 0x00, rt, rd, 0) }
        fn mtc0(rt: u32, rd: u32) -> u32 { cop(0x10, 0x04, rt, rd, 0) }
        fn mfc2(rt: u32, vs: u32, e: u32) -> u32 { cop(0x12, 0x00, rt, vs, e) }
        fn mtc2(rt: u32, vs: u32, e: u32) -> u32 { cop(0x12, 0x04, rt, vs, e) }
        fn cfc2(rt: u32, cd: u32) -> u32 { cop(0x12, 0x02, rt, cd, 0) }
        fn ctc2(rt: u32, cd: u32) -> u32 { cop(0x12, 0x06, rt, cd, 0) }
        fn vu(funct: u32, vd: u32, vs: u32, vt: u32, e: u32) -> u32 {
            (0x12 << 26) | (1 << 25) | (e << 21) | (vt << 16) | (vs << 11) | (vd << 6) | funct
        }
        fn lwc2(op: u32, vt: u32, base: u32) -> u32 { (0x32 << 26) | (base << 21) | (vt << 16) | (op << 11) }
        fn swc2(op: u32, vt: u32, base: u32) -> u32 { (0x3a << 26) | (base << 21) | (vt << 16) | (op << 11) }
        const VMULF: u32 = 0x00;
        const VMUDH: u32 = 0x07;
        const VADD: u32 = 0x10;
        const VSUBC: u32 = 0x15;
        const VADDC: u32 = 0x14;
        const VLT: u32 = 0x20;
        const VMRG: u32 = 0x27;
        const VAND: u32 = 0x28;
        const VNOP: u32 = 0x37;
        const LQV: u32 = 0x04;
        const LPV: u32 = 0x06;
        const LTV: u32 = 0x0b;
        const SQV: u32 = 0x04;
        const NOP: u32 = 0;

        fn seq(words: &[u32]) -> u64 {
            run(&words.iter().map(|&w| (w, S)).collect::<Vec<_>>())
        }

        #[test]
        fn write_latency_examples() {
            assert_eq!(seq(&[vu(VSUBC, 2, 10, 11, 0), vu(VLT, 2, 2, 12, 0)]), 5, "vlt waits 3");
            let vnop = vu(VNOP, 0, 0, 0, 0);
            assert_eq!(seq(&[vu(VSUBC, 2, 10, 11, 0), vnop, vnop, vnop, vu(VLT, 2, 2, 12, 0)]), 5);
            assert_eq!(seq(&[lw(T0, S0), sll(T0, T0, 2)]), 4, "sll waits 2");
            assert_eq!(seq(&[lwc2(LPV, 0, S0), vu(VADDC, 0, 0, 1, 0)]), 5, "vaddc waits 3");
            assert_eq!(seq(&[lwc2(LTV, 8, S0), vu(VADDC, 0, 0, 11, 0)]), 5, "ltv writes $v08-$v15");
        }

        #[test]
        fn branch_examples() {
            let taken = Slot::Delay { taken: true };
            // and, bnez, vmulf (delay), bubble, target at cycle 4.
            let a = [(andi(T0, T0, 1), S), (bnez(T0, 1), S), (vu(VMULF, 0, 1, 2, 0), taken), (addiu(A0, A0, 1), S)];
            assert_eq!(run(&a), 5);
            // The delay slot waits one cycle for the load, which delays the bubble.
            let b = [(lw(A0, S0), S), (bnez(T0, 1), S), (addiu(A0, A0, 8), taken), (addiu(A0, A0, 1), S)];
            assert_eq!(run(&b), 6);
        }

        #[test]
        fn store_after_load_examples() {
            assert_eq!(seq(&[lw(T0, S0), NOP, swc2(SQV, 4, S1)]), 4);
            assert_eq!(seq(&[lw(T0, S0), NOP, mtc0(V0, SP_STATUS)]), 4);
            assert_eq!(seq(&[lw(T0, S0), NOP, mfc0(V0, SP_STATUS)]), 4);
            assert_eq!(seq(&[mtc2(T0, 4, 2), NOP, sw(T8, S1, 4)]), 4);
            assert_eq!(seq(&[mtc2(T0, 4, 0), NOP, cfc2(V0, VCC)]), 4);
        }

        #[test]
        fn dual_issue_examples() {
            let vmudh = vu(VMUDH, 2, 4, 6, 0xf);
            assert_eq!(seq(&[vmudh, add(T0, T0, T1)]), 1);
            assert_eq!(seq(&[add(T0, T0, T1), vmudh]), 1);
            let vand = vu(VAND, 4, 30, 31, 0);
            assert_eq!(seq(&[vand, lwc2(LQV, 4, S0)]), 2, "both write $v04");
            assert_eq!(seq(&[vand, mfc2(T0, 4, 4)]), 5, "mfc2 reads $v04");
            assert_eq!(seq(&[mfc2(T0, 4, 4), vand]), 1);
            assert_eq!(seq(&[ctc2(T0, VCO), vu(VADD, 0, 1, 2, 0)]), 2);
            assert_eq!(seq(&[vu(VMRG, 0, 1, 2, 0), ctc2(T0, VCC)]), 2);
        }

        #[test]
        fn a_pair_is_chosen_before_stalls_and_stalls_together() {
            // lqv 1, addi 2, addi+vadd paired at 5 (vadd waits for $v20), addi 6.
            let words = [
                lwc2(LQV, 20, S0),
                addi(T1, T1, 1),
                addi(T2, T2, 2),
                vu(VADD, 20, 20, 21, 0),
                addi(T3, T3, 3),
            ];
            assert_eq!(seq(&words), 6);
        }
    }

    /// The scoreboard written directly from the rules in the module header: an
    /// absolute ready cycle per register.
    mod timestamps {
        use super::super::*;

        fn gpr(set: RegSet) -> u32 {
            set.regs as u32
        }

        fn vr(set: RegSet) -> u32 {
            (set.regs >> 32) as u32
        }

        #[derive(Clone, Copy, Debug)]
        struct OpenIssue {
            unit: Unit,
            writes: RegSet,
            cycle: u64,
        }

        /// Scoreboard over an executed instruction stream. The cycle count starts at
        /// zero for each fresh pipeline; hazards carry across calls on one machine.
        #[derive(Clone, Debug)]
        pub(super) struct TimestampPipeline {
            next_issue: u64,
            gpr_ready: [u64; 32],
            vr_ready: [u64; 32],
            last_load: Option<u64>,
            open: Option<OpenIssue>,
            at_branch_target: bool,
        }

        impl Default for TimestampPipeline {
            fn default() -> Self {
                Self {
                    next_issue: 0,
                    gpr_ready: [0; 32],
                    vr_ready: [0; 32],
                    last_load: None,
                    open: None,
                    at_branch_target: false,
                }
            }
        }

        fn ready_at(ready: &[u64; 32], mask: u32) -> u64 {
            let mut latest = 0;
            let mut bits = mask;
            while bits != 0 {
                let reg = bits.trailing_zeros() as usize;
                latest = latest.max(ready[reg]);
                bits &= bits - 1;
            }
            latest
        }

        fn mark_ready(ready: &mut [u64; 32], mask: u32, at: u64) {
            let mut bits = mask;
            while bits != 0 {
                ready[bits.trailing_zeros() as usize] = at;
                bits &= bits - 1;
            }
        }

        impl TimestampPipeline {
            /// RSP cycles elapsed: the first cycle at which another instruction could
            /// issue.
            pub(super) const fn cycles(&self) -> u64 {
                self.next_issue
            }

            /// The bubble following a taken delay slot is outside its issue cycle.
            pub(super) fn last_issue_end(&self) -> u64 {
                self.next_issue - u64::from(self.at_branch_target)
            }

            /// Return the previous instruction's final end of issue. A second
            /// instruction that pairs can stall both units after the first issued
            /// provisionally. An independent stall cannot move the previous end.
            pub(super) fn issue_resolving_previous(&mut self, op: &OpTiming, pc: u32, slot: Slot) -> u64 {
                let previous = self.last_issue_end();
                let operands = ready_at(&self.gpr_ready, gpr(op.reads)).max(ready_at(&self.vr_ready, vr(op.reads)));
                let at_target = std::mem::take(&mut self.at_branch_target);
                let delay = matches!(slot, Slot::Delay { .. });
                let paired_with = self.open.take().filter(|first| {
                    !delay
                        && !op.branch
                        && first.unit != op.unit
                        && !first.writes.intersects(op.reads.union(op.writes))
                });
                let mut cycle = match paired_with {
                    Some(first) => first.cycle.max(operands),
                    None => self.next_issue.max(operands),
                };
                if op.store && self.last_load.is_some_and(|load| cycle == load + 2) {
                    cycle += 1;
                }
                self.next_issue = self.next_issue.max(cycle + 1);
                if op.load {
                    self.last_load = Some(cycle);
                }
                let ready = cycle + op.result.latency();
                mark_ready(&mut self.gpr_ready, gpr(op.writes), ready);
                mark_ready(&mut self.vr_ready, vr(op.writes), ready);
                let pairable = paired_with.is_none() && !delay && !op.branch && !(at_target && pc & 4 != 0);
                self.open = pairable.then_some(OpenIssue { unit: op.unit, writes: op.writes, cycle });
                if let Slot::Delay { taken: true } = slot {
                    self.next_issue += 1;
                    self.at_branch_target = true;
                }
                if paired_with.is_some() { cycle + 1 } else { previous }
            }
        }
    }

    #[test]
    fn busy_sets_agree_with_per_register_ready_cycles() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = move |bound: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u32 % bound
        };
        for _ in 0..200 {
            let mut masks = RspPipeline::default();
            let mut stamps = timestamps::TimestampPipeline::default();
            for step in 0..5_000 {
                // Few registers, so dependencies, pairs and hazards are dense.
                let (rd, rs, rt) = (random(4), random(4), random(4));
                let sub = random(64);
                let word = match random(8) {
                    0 | 1 => (0x12 << 26) | (1 << 25) | (rt << 16) | (rs << 11) | (rd << 6) | sub,
                    2 => (0x32 << 26) | (rs << 21) | (rt << 16) | (random(12) << 11),
                    3 => (0x3a << 26) | (rs << 21) | (rt << 16) | (random(12) << 11),
                    4 => ([0x23, 0x24, 0x2b, 0x28][random(4) as usize] << 26) | (rs << 21) | (rt << 16),
                    5 => ([0x10, 0x12][random(2) as usize] << 26)
                        | ([0, 2, 4, 6][random(4) as usize] << 21)
                        | (rt << 16)
                        | (rd << 11),
                    6 => ([0x04, 0x05, 0x02, 0x03][random(4) as usize] << 26) | (rs << 21) | (rt << 16),
                    _ => (rs << 21) | (rt << 16) | (rd << 11) | 0x21,
                };
                let slot = match random(6) {
                    0 => Slot::Delay { taken: true },
                    1 => Slot::Delay { taken: false },
                    _ => S,
                };
                let pc = 0x1000 + 4 * random(2);
                let op = OpTiming::of(&decode(word, pc));
                assert_eq!(
                    masks.issue_resolving_previous(&op, pc, slot),
                    stamps.issue_resolving_previous(&op, pc, slot),
                    "previous end at step {step}: {word:#010x} {slot:?}"
                );
                assert_eq!(masks.cycles(), stamps.cycles(), "cycles at step {step}");
                assert_eq!(masks.last_issue_end(), stamps.last_issue_end());
            }
        }
    }

    #[test]
    fn master_cycles_are_three_halves_rounded_up() {
        assert_eq!(rsp_cycles_to_master(0), 1);
        assert_eq!(rsp_cycles_to_master(1), 2);
        assert_eq!(rsp_cycles_to_master(2), 3);
        assert_eq!(rsp_cycles_to_master(1_000), 1_500);
    }

    #[test]
    fn fast_timing_and_branchless_issue_match_reference_pipeline() {
        let mut seed = 0x517C_C1B7_2722_0A95u64;
        let mut next_u32 = move |bound: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) as u32 % bound
        };
        let mut ref_pipe = RspPipeline::default();
        let mut fast_pipe = RspPipeline::default();
        let mut seq_fast: Vec<FastOpTiming> = Vec::with_capacity(16);
        let mut seq_ref: Vec<(OpTiming, u32)> = Vec::with_capacity(16);

        let mut pc = 0x1000u32;
        for block in 0..400usize {
            seq_fast.clear();
            seq_ref.clear();
            let block_len = 1 + (next_u32(12) as usize);
            let start_pc = pc;
            for _ in 0..block_len {
                let (rd, rs, rt) = (next_u32(4), next_u32(4), next_u32(4));
                let sub = next_u32(64);
                let word = match next_u32(7) {
                    0 | 1 => (0x12 << 26) | (1 << 25) | (rt << 16) | (rs << 11) | (rd << 6) | sub,
                    2 => (0x32 << 26) | (rs << 21) | (rt << 16) | (next_u32(12) << 11),
                    3 => (0x3a << 26) | (rs << 21) | (rt << 16) | (next_u32(12) << 11),
                    4 => ([0x23, 0x24, 0x2b, 0x28][next_u32(4) as usize] << 26)
                        | (rs << 21)
                        | (rt << 16),
                    5 => ([0x10, 0x12][next_u32(2) as usize] << 26)
                        | ([0, 2, 4, 6][next_u32(4) as usize] << 21)
                        | (rt << 16)
                        | (rd << 11),
                    _ => (rs << 21) | (rt << 16) | (rd << 11) | 0x21,
                };
                let op = OpTiming::of(&decode(word, pc));
                let fast = FastOpTiming::from_timing(&op);
                assert_eq!(fast.unit(), op.unit);
                assert_eq!(fast.is_load(), op.load);
                assert_eq!(fast.is_store(), op.store);
                assert_eq!(fast.is_branch(), op.branch);
                assert_eq!(fast.writes(), op.writes);
                assert_eq!(fast.touched(), op.reads.union(op.writes));
                seq_fast.push(fast);
                seq_ref.push((op, pc));
                pc = 0x1000 | ((pc + 4) & 0x0ffc);
            }
            for (op, op_pc) in &seq_ref {
                ref_pipe.issue(op, *op_pc, S);
            }
            fast_pipe.issue_fast_slice(&seq_fast, start_pc);
            assert_eq!(
                fast_pipe.cycles(),
                ref_pipe.cycles(),
                "slice cycles mismatch at block {block}"
            );
            assert_eq!(
                fast_pipe.snapshot_relative(),
                ref_pipe.snapshot_relative(),
                "slice relative state mismatch at block {block}"
            );

            // Follow with a branch + delay slot (taken or not-taken).
            let rs = next_u32(4);
            let rt = next_u32(4);
            let branch_word = (0x05 << 26) | (rs << 21) | (rt << 16) | 2;
            let branch_op = OpTiming::of(&decode(branch_word, pc));
            let branch_fast = FastOpTiming::from_timing(&branch_op);
            let ref_prev = ref_pipe.issue_resolving_previous(&branch_op, pc, S);
            let fast_prev = fast_pipe.issue_fast_resolving_previous(&branch_fast, pc, S);
            assert_eq!(fast_prev, ref_prev, "branch previous end at block {block}");
            pc = 0x1000 | ((pc + 4) & 0x0ffc);

            let delay_word = match next_u32(4) {
                0 => 0,
                1 => (0x23 << 26) | (rs << 21) | (rt << 16),
                2 => (0x2b << 26) | (rs << 21) | (rt << 16),
                _ => (0x12 << 26) | (1 << 25) | (rt << 16) | (rs << 11) | (rs << 6) | 0x0f,
            };
            let delay_op = OpTiming::of(&decode(delay_word, pc));
            let delay_fast = FastOpTiming::from_timing(&delay_op);
            let taken = next_u32(2) != 0;
            let ref_d = ref_pipe.issue_resolving_previous(&delay_op, pc, Slot::Delay { taken });
            let fast_d =
                fast_pipe.issue_fast_resolving_previous(&delay_fast, pc, Slot::Delay { taken });
            assert_eq!(fast_d, ref_d, "delay previous end at block {block}");
            assert_eq!(fast_pipe.cycles(), ref_pipe.cycles());
            assert_eq!(fast_pipe.snapshot_relative(), ref_pipe.snapshot_relative());
            pc = 0x1000 | ((pc + if taken { 8 } else { 4 }) & 0x0ffc);
        }
    }

    #[test]
    fn pipe_block_memo_matches_step_by_step_across_hazard_states_and_evictions() {
        // Construct blocks with loads, stores, vector ops, and branches to cover
        // relative_load_hazard in {0, 1, 2, 3}, both pairing units, and set evictions.
        let blocks: &[&[u32]] = &[
            &[
                (0x23 << 26) | (1 << 21) | (2 << 16), // lw r2, 0(r1) -> load hazard
                (0x12 << 26) | (1 << 25) | (2 << 16) | (1 << 11) | (3 << 6) | 0x0f, // vmadh
                (0x2b << 26) | (1 << 21) | (2 << 16), // sw r2, 0(r1)
            ],
            &[
                (0x2b << 26) | (1 << 21) | (3 << 16), // sw (probes entry load_hazard)
                (0x09 << 26) | (2 << 21) | (2 << 16) | 1, // addiu r2, r2, 1
            ],
            &[
                (0x32 << 26) | (1 << 21) | (4 << 16) | (4 << 11), // lqv v4, 0(r1)
                (0x3a << 26) | (1 << 21) | (4 << 16) | (4 << 11), // sqv v4, 0(r1)
                (0x23 << 26) | (2 << 21) | (1 << 16), // lw r1, 0(r2) (leaves load_hazard=+1)
            ],
            &[
                (0x12 << 26) | (1 << 25) | (3 << 16) | (3 << 11) | (4 << 6) | 0x10, // vadd
                (0x23 << 26) | (1 << 21) | (2 << 16), // lw
            ],
        ];
        let mut ref_pipe = RspPipeline::default();
        let mut memo_pipe = RspPipeline::default();
        let mut memo = PipeBlockMemo::new();

        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        for iter in 0..1_000u32 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let b_idx = (seed as usize) % blocks.len();
            let taken = ((seed >> 8) & 1) != 0;
            // Fold the high key bits back onto identical low bits to exercise eviction.
            let pc_idx = b_idx * 129;
            let start_pc = 0x1000 + (pc_idx as u32) * 4;
            let words = blocks[b_idx];
            let branch_pc = 0x1000 | ((start_pc + (words.len() as u32) * 4) & 0x0ffc);
            let delay_pc = 0x1000 | ((branch_pc + 4) & 0x0ffc);
            let branch_op = OpTiming::of(&decode((0x05 << 26) | (2 << 21) | 1, branch_pc));
            let delay_op = OpTiming::of(&decode((0x2b << 26) | (1 << 21) | (2 << 16), delay_pc));

            let ops: Vec<OpTiming> = words
                .iter()
                .enumerate()
                .map(|(k, &w)| OpTiming::of(&decode(w, start_pc + 4 * k as u32)))
                .collect();
            let fast_ops: Vec<FastOpTiming> = ops.iter().map(FastOpTiming::from_timing).collect();

            for (k, op) in ops.iter().enumerate() {
                ref_pipe.issue(op, start_pc + 4 * k as u32, S);
            }
            ref_pipe.issue(&branch_op, branch_pc, S);
            ref_pipe.issue(&delay_op, delay_pc, Slot::Delay { taken });

            let key = ((pc_idx as u32) << 1) | u32::from(taken);
            assert_eq!(PipeBlockMemo::set_index(key), usize::from(taken));
            if !memo.lookup_and_apply(key, &mut memo_pipe) {
                let entry = memo_pipe.snapshot_relative();
                let before = memo_pipe.cycles();
                memo_pipe.issue_fast_slice(&fast_ops, start_pc);
                memo_pipe.issue_fast_resolving_previous(
                    &FastOpTiming::from_timing(&branch_op),
                    branch_pc,
                    S,
                );
                memo_pipe.issue_fast_resolving_previous(
                    &FastOpTiming::from_timing(&delay_op),
                    delay_pc,
                    Slot::Delay { taken },
                );
                memo.record(
                    key,
                    entry,
                    memo_pipe.cycles() - before,
                    memo_pipe.snapshot_relative(),
                );
            }

            assert_eq!(
                memo_pipe.cycles(),
                ref_pipe.cycles(),
                "memo cycles mismatch at iter {iter} block {b_idx} taken={taken}"
            );
            assert_eq!(
                memo_pipe.snapshot_relative(),
                ref_pipe.snapshot_relative(),
                "memo relative state mismatch at iter {iter} block {b_idx} taken={taken}"
            );
        }
    }
}
