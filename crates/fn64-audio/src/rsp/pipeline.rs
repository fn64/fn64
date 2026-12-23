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

/// All ones when `condition` holds.
#[inline(always)]
fn mask(condition: bool) -> u64 {
    0u64.wrapping_sub(u64::from(condition))
}

/// `busy` renamed for a `next_issue` that moved `cycles` forward.
#[inline(always)]
fn aged(busy: [u64; MAX_LATENCY], cycles: u64) -> [u64; MAX_LATENCY] {
    let [zero, one, two, three] = busy;
    let by_one = mask(cycles & 1 != 0);
    let [zero, one, two, three] = [
        (one & by_one) | (zero & !by_one),
        (two & by_one) | (one & !by_one),
        (three & by_one) | (two & !by_one),
        three & !by_one,
    ];
    let by_two = mask(cycles & 2 != 0);
    let within = mask(cycles < MAX_LATENCY as u64);
    [
        ((two & by_two) | (zero & !by_two)) & within,
        ((three & by_two) | (one & !by_two)) & within,
        two & !by_two & within,
        three & !by_two & within,
    ]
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
        // Both waits count from `next_issue - 1`, the open pair's cycle.
        let [zero, one, two, three] = self.busy.map(|busy| u64::from(busy & op.reads.regs != 0));
        let operands = zero + one + two + three;
        let mut wait = operands.max(u64::from(!paired));
        wait += u64::from(op.store & (self.load_hazard == self.next_issue + wait - 1));
        let cycle = self.next_issue + wait - 1;
        self.next_issue = cycle + 1;
        self.load_hazard = if op.load { cycle + 2 } else { self.load_hazard };

        let latency = op.result.latency();
        let busy = aged(self.busy, wait);
        self.busy = std::array::from_fn(|k| {
            (busy[k] & !op.writes.regs) | (op.writes.regs & mask((k as u64) < latency))
        });
        let pairable = !paired & !unpairable & !(self.at_branch_target & (pc & 4 != 0));
        self.pairs_with = if pairable { Some(op.unit.other()) } else { None };
        self.open_writes = op.writes;
        self.at_branch_target = false;
        if let Slot::Delay { taken: true } = slot {
            self.next_issue += 1;
            self.busy = aged(self.busy, 1);
            self.at_branch_target = true;
        }
        if paired { cycle + 1 } else { previous }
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
}
