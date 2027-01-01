//! Direct-threaded straight-line instructions for the cached interpreter.
//! Selector classes follow RSP-VU-ISA.md. The generic path uses the same
//! decoder and operation bodies as individual cached instructions.
//! The slice passed to a handler ends at the next control/event boundary or
//! budget cut. Even without tail-call optimization the chain is bounded.

use super::*;

type Handler = fn(&mut RspMachine<'_>, FastInstr, &[Op]);

#[derive(Clone, Copy, Debug)]
pub(super) struct Op {
    run: Handler,
    pub(super) instr: FastInstr,
}

#[inline(always)]
fn next(machine: &mut RspMachine<'_>, ops: &[Op]) {
    if let Some((op, tail)) = ops.split_first() {
        (op.run)(machine, op.instr, tail);
    }
}

#[inline(always)]
pub(super) fn execute(machine: &mut RspMachine<'_>, ops: &[Op]) {
    if ops.len() <= 64 {
        return next(machine, ops);
    }
    for chunk in ops.chunks(64) {
        next(machine, chunk);
    }
}

fn generic(machine: &mut RspMachine<'_>, instr: FastInstr, tail: &[Op]) {
    exec_fast_straight_op(machine, instr);
    next(machine, tail);
}

// Give LLVM a fixed opcode per handler, keeping the same operation bodies
// as single-step execution. The register operands remain dynamic.
macro_rules! specialize {
    ($instr:expr; $($pattern:pat),+ $(,)?) => {
        match $instr {
            $($pattern => |machine, instr, tail| {
                let $pattern = instr else { unreachable!() };
                exec_fast_straight_op(machine, instr);
                next(machine, tail);
            },)+
            _ => generic,
        }
    };
}

// Encode the selector class in the handler so the lane, pair, quarter
// or broadcast shuffle can fold at compile time while e stays dynamic.
macro_rules! vector {
    ($op:expr, $e:expr; $($kind:ident),+ $(,)?) => {
        match ($op, $e) {
            $((VuOp::$kind, 0 | 1) => |m, instr, tail| {
                compute(m, instr, VuOp::$kind, |_| 0);
                next(m, tail)
            },
            (VuOp::$kind, 8..=15) => |m, instr, tail| {
                compute(m, instr, VuOp::$kind, |e| e | 8);
                next(m, tail)
            },
            (VuOp::$kind, 2 | 3) => |m, instr, tail| {
                compute(m, instr, VuOp::$kind, |e| 2 | (e & 1));
                next(m, tail)
            },
            (VuOp::$kind, _) => |m, instr, tail| {
                compute(m, instr, VuOp::$kind, |e| 4 | (e & 3));
                next(m, tail)
            },)+
            _ => generic,
        }
    };
}

#[inline(always)]
fn compute(
    machine: &mut RspMachine<'_>,
    instr: FastInstr,
    op: VuOp,
    select: impl FnOnce(u8) -> u8,
) {
    let FastInstr::Vu {
        vd, vs, vt, e, de, ..
    } = instr
    else {
        unreachable!()
    };
    crate::rsp::ops::dispatch_specialized(machine.vu(), op, vd, vs, vt, select(e), de);
}

impl Op {
    pub(super) fn compile(instr: FastInstr) -> Self {
        use FastInstr::*;
        let run: Handler = match instr {
            Vu { op: VuOp::Vsar, .. } => |m, i, tail| {
                let Vu { vd, e, .. } = i else { unreachable!() };
                crate::rsp::vu_ops::mac::vsar_fast(m.vu(), usize::from(vd & 31), usize::from(e));
                next(m, tail)
            },
            Vu {
                op: VuOp::Vmov,
                e: 8..=15,
                ..
            } => scalar_vu::<false>,
            Vu {
                op: VuOp::Vrcph | VuOp::Vrsqh,
                e: 8..=15,
                ..
            } => scalar_vu::<true>,
            VLoad {
                op: VLoadOp::Lrv,
                elem: 0,
                ..
            } => load_right,
            VLoad {
                op: VLoadOp::Luv,
                elem: 0,
                ..
            } => packed::<7>,
            VLoad {
                op: VLoadOp::Lpv,
                elem: 0,
                ..
            } => packed::<8>,
            Vu { op, e, .. } => vector!(op, e;
                Vmulf, Vmulu, Vmudl, Vmudm, Vmudn, Vmudh, Vmacf, Vmacu,
                Vmadl, Vmadm, Vmadn, Vmadh, Vadd, Vsub, Vaddc, Vsubc,
                Vabs, Vlt, Vge, Vmrg, Vand, Vor, Vxor,
            ),
            VLoad {
                op: VLoadOp::Lqv,
                elem: 0,
                ..
            } => load::<16>,
            VLoad {
                op: VLoadOp::Ldv,
                elem: 0 | 8,
                ..
            } => load::<8>,
            VLoad {
                op: VLoadOp::Llv,
                elem: 0 | 4 | 8 | 12,
                ..
            } => load::<4>,
            VLoad {
                op: VLoadOp::Lsv,
                elem,
                ..
            } if elem & 1 == 0 => load::<2>,
            VStore {
                op: VStoreOp::Sqv,
                elem: 0,
                ..
            } => store::<16>,
            VStore {
                op: VStoreOp::Sdv,
                elem: 0 | 8,
                ..
            } => store::<8>,
            VStore {
                op: VStoreOp::Slv,
                elem: 0 | 4 | 8 | 12,
                ..
            } => store::<4>,
            VStore {
                op: VStoreOp::Ssv,
                elem,
                ..
            } if elem & 1 == 0 => store::<2>,
            _ => specialize!(instr;
                Nop, Addiu {..}, Andi {..}, Ori {..}, Lui {..},
                AluReg { op: AluRegOp::Add | AluRegOp::Addu, .. },
                AluReg { op: AluRegOp::Sub | AluRegOp::Subu, .. },
                AluReg { op: AluRegOp::And, .. },
                AluReg { op: AluRegOp::Or, .. },
                Shift { op: ShiftOp::Sll, .. },
                Shift { op: ShiftOp::Srl, .. },
                Load { op: LoadOp::Lw, .. }, Load { op: LoadOp::Lh, .. },
                Load { op: LoadOp::Lhu, .. }, Load { op: LoadOp::Lbu, .. },
                Store { op: StoreOp::Sw, .. }, Store { op: StoreOp::Sh, .. },
                Store { op: StoreOp::Sb, .. },
                Mfc0Zero {..}, Mtc2 {..}, Mfc2 {..},
                VLoad {..}, VStore {..},
            ),
        };
        Self { run, instr }
    }
}

fn load<const N: usize>(machine: &mut RspMachine<'_>, instr: FastInstr, tail: &[Op]) {
    let FastInstr::VLoad {
        vt,
        elem,
        base,
        off,
        ..
    } = instr
    else {
        unreachable!()
    };
    let base = machine.reg(base & 31);
    let addr = base.wrapping_add_signed(i32::from(off) * N as i32);
    if addr & (if N == 16 { 15 } else { 1 }) == 0 {
        let reg = &mut machine.ctx.rsp.regs.r[usize::from(vt & 31)];
        let start = usize::from(elem & (16 - N) as u8) / 2;
        if N == 16 {
            *reg = machine.dmem.read_row(addr);
        } else {
            machine
                .dmem
                .read_aligned_halves(addr, &mut reg[start..start + N / 2]);
        }
    } else {
        return generic(machine, instr, tail);
    }
    next(machine, tail);
}

fn store<const N: usize>(machine: &mut RspMachine<'_>, instr: FastInstr, tail: &[Op]) {
    let FastInstr::VStore {
        vt,
        elem,
        base,
        off,
        ..
    } = instr
    else {
        unreachable!()
    };
    let base = machine.reg(base & 31);
    let addr = base.wrapping_add_signed(i32::from(off) * N as i32);
    let reg = &machine.ctx.rsp.regs.r[usize::from(vt & 31)];
    let start = usize::from(elem & (16 - N) as u8) / 2;
    let stored = addr & (if N == 16 { 15 } else { 1 }) == 0
        && if N == 16 {
            machine.dmem.write_row(addr, reg)
        } else {
            machine
                .dmem
                .write_aligned_halves(addr, reg[start..start + N / 2].iter().copied())
        };
    if !stored {
        return generic(machine, instr, tail);
    }
    next(machine, tail);
}

fn load_right(machine: &mut RspMachine<'_>, instr: FastInstr, tail: &[Op]) {
    let FastInstr::VLoad { vt, base, off, .. } = instr else {
        unreachable!()
    };
    let addr = machine
        .reg(base & 31)
        .wrapping_add_signed(i32::from(off) * 16);
    if addr & 1 != 0 {
        return generic(machine, instr, tail);
    }
    let reg = &mut machine.ctx.rsp.regs.r[usize::from(vt & 31)];
    let start = 8 - ((addr as usize & 15) / 2);
    machine
        .dmem
        .read_aligned_halves(addr & !15, &mut reg[start..]);
    next(machine, tail)
}

fn packed<const SHIFT: u32>(machine: &mut RspMachine<'_>, instr: FastInstr, tail: &[Op]) {
    let FastInstr::VLoad { vt, base, off, .. } = instr else {
        unreachable!()
    };
    let addr = machine
        .reg(base & 31)
        .wrapping_add_signed(i32::from(off) * 8);
    if addr & 7 != 0 {
        return generic(machine, instr, tail);
    }
    let start = (addr & 0xff8) as usize;
    let bytes = &machine.dmem.as_bytes()[start..start + 8];
    machine.ctx.rsp.regs.r[usize::from(vt & 31)] =
        std::array::from_fn(|i| i16::from(bytes[i ^ 3]) << SHIFT);
    next(machine, tail)
}

fn scalar_vu<const HIGH: bool>(machine: &mut RspMachine<'_>, instr: FastInstr, tail: &[Op]) {
    let FastInstr::Vu { vd, vt, e, de, .. } = instr else {
        unreachable!()
    };
    let state = machine.vu();
    let value = state.regs.r[usize::from(vt & 31)][usize::from(e & 7)];
    state.acc.write_lo_lanes(&[value; 8]);
    state.regs.r[usize::from(vd & 31)][usize::from(de & 7)] = if HIGH {
        state.div_in = value as u16;
        state.div_in_loaded = true;
        state.div_out as i16
    } else {
        value
    };
    next(machine, tail)
}

#[inline(always)]
pub(super) fn execute_one(machine: &mut RspMachine<'_>, op: &Op) {
    (op.run)(machine, op.instr, &[]);
}
