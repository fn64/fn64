//! Block-clock host for C fixed turns. Only integers and immutable tables cross
//! the ABI. The guest context, checked memory and typed exits stay in Rust.
use crate::semantic::{self, FaultSite, Step, StepFault};
use crate::{
    cpi, finalize_executable_write_exit, post_straight_instruction_exit, BankId, BlockExit,
    BlockRun, CpuFault, CpuFaultKind, ExecutionKey, GuestPc, InstructionBudget, Rdram,
    RecompContext, VerifiedTurn, WidePc,
};
use std::ops::Range;

pub const NEEDS_COP1: u16 = 1 << 8;
pub const CHECK_NEXT: u16 = 1 << 9;

/// The result of a pure C operation. A link writes the sign-extended resume
/// address even when a conditional link branch falls through.
#[repr(C)]
pub struct Effect {
    pub value: u64,
    pub dest: u32,
    pub kind: u32,
}

#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Write,
    Checked,
    Transfer,
    Call,
    Jump,
    JumpLink,
    Yield,
    Annul,
}

impl Effect {
    fn kind(&self) -> Kind {
        use Kind::*;
        [Write, Checked, Transfer, Call, Jump, JumpLink, Yield, Annul][self.kind as usize]
    }
}

pub struct Shard<'a> {
    pub bank: BankId,
    pub extent: Range<u32>,
    pub base: u32,
    pub words: &'a [u32],
    pub turns: &'a [u16],
    pub operation: fn(u32, u64, u64, u32) -> Effect,
}

impl Shard<'_> {
    fn key(&self, pc: u32) -> ExecutionKey {
        ExecutionKey::new(self.bank, GuestPc::new(pc))
    }

    fn transfer(&self, pc: u32) -> BlockExit {
        if self.extent.contains(&pc) {
            BlockExit::Transfer(self.key(pc))
        } else {
            self.resolve(pc)
        }
    }

    fn resolve(&self, pc: u32) -> BlockExit {
        BlockExit::ResolveTransfer {
            source_bank: self.bank,
            target_pc: GuestPc::new(pc),
        }
    }

    fn effect(&self, index: usize, ctx: &RecompContext) -> Effect {
        let word = self.words[index];
        (self.operation)(
            index as u32,
            ctx.r((word >> 21 & 31) as u8),
            ctx.r((word >> 16 & 31) as u8),
            u32::from(ctx.fpu_cond),
        )
    }

    pub fn run(
        &self,
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let base = entry.pc.get();
        let mut stall = 0;
        let mut retired = 0;
        let mut unfetched = 0;
        let exit = 'run: {
            if entry.bank != self.bank {
                break 'run BlockExit::Fault(CpuFault {
                    at: entry,
                    kind: CpuFaultKind::UnknownBank,
                });
            }
            if !entry.pc.is_instruction_aligned() {
                retired = 1;
                unfetched = 1;
                break 'run BlockExit::Fault(CpuFault::instruction_address_error(entry));
            }
            let first = (base.wrapping_sub(self.base) / 4) as usize;
            let flags = self.turns.get(first).copied().unwrap_or(0);
            let len = usize::from(flags & 255);
            if len == 0
                || !ctx.in_kernel_mode()
                || flags & NEEDS_COP1 != 0 && ctx.cop0_status & (1 << 29) == 0
            {
                break 'run BlockExit::Fault(CpuFault {
                    at: entry,
                    kind: CpuFaultKind::MissingAotEntry,
                });
            }
            let checked = &self.words[first..first + len + usize::from(flags & CHECK_NEXT != 0)];
            let mut code = match VerifiedTurn::begin(entry, checked, mem) {
                Ok(code) => code,
                Err(exit) => break 'run exit,
            };
            let turn = &checked[..len];
            loop {
                let i = retired as usize;
                let pc = base + retired * 4;
                let word = turn[i];
                let op = self.effect(first + i, ctx);
                let kind = op.kind();
                let pair = !matches!(kind, Kind::Write | Kind::Checked);
                if pair
                    && !budget.can_fit(retired, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
                {
                    break 'run BlockExit::Checkpoint(self.key(pc));
                }
                if i != 0 {
                    stall += cpi::interlock_stall(turn[i - 1], word);
                }
                stall += cpi::own_stall(word);
                let straight =
                    |effect: Effect, word, site, ctx: &mut RecompContext, mem: &mut Rdram<'_>| {
                        if effect.kind() == Kind::Write {
                            ctx.set_r(effect.dest as u8, effect.value);
                            ctx.advance_cop0_random(1);
                            return Ok(());
                        }
                        assert!(effect.kind() == Kind::Checked);
                        let fetch = cpi::TurnStart::generated(base);
                        match semantic::execute_word_with_fetch(
                            self.bank,
                            site,
                            word,
                            retired,
                            ctx,
                            mem,
                            Some(fetch),
                        ) {
                            Ok(Step::Fallthrough { .. }) => Ok(()),
                            Ok(Step::Exit { .. }) => {
                                unreachable!("control transfer in straight C arm")
                            }
                            Err(StepFault::Cpu { fault, attempted }) => {
                                Err((BlockExit::Fault(fault), attempted))
                            }
                            Err(StepFault::Unsupported(op)) => {
                                Err((BlockExit::Fault(op.into_cpu_fault()), 0))
                            }
                        }
                    };
                if !pair {
                    if let Err((exit, attempted)) =
                        straight(op, word, FaultSite::straight(pc), ctx, mem)
                    {
                        retired += attempted;
                        break 'run exit;
                    }
                    retired += 1;
                    let next = pc + 4;
                    let more = (retired as usize) < len;
                    if let Some(exit) = post_straight_instruction_exit(
                        self.bank,
                        GuestPc::new(next),
                        retired,
                        budget,
                        more,
                    ) {
                        break 'run exit;
                    }
                    if !more {
                        break 'run self.transfer(next);
                    }
                    if cpi::is_memory_op(word)
                        && !code.rest_unchanged(GuestPc::new(next), turn, retired, mem)
                    {
                        break 'run self.resolve(next);
                    }
                    continue;
                }
                let slot = turn[i + 1];
                stall += cpi::interlock_stall(word, slot) + cpi::own_stall(slot);
                let resume = pc + 8;
                ctx.advance_cop0_random(1);
                ctx.set_r32(op.dest as u8, resume as i32);
                if kind == Kind::Annul {
                    ctx.advance_cop0_random(1);
                } else {
                    let delay = self.effect(first + i + 1, ctx);
                    if let Err((exit, attempted)) =
                        straight(delay, slot, FaultSite::in_slot(pc + 4, pc), ctx, mem)
                    {
                        retired += attempted;
                        break 'run exit;
                    }
                }
                retired += 2;
                let target = op.value as u32;
                if kind == Kind::Yield {
                    break 'run BlockExit::Yield(self.key(pc));
                }
                if matches!(kind, Kind::Jump | Kind::JumpLink) {
                    if let Some(wide) = WidePc::new(op.value) {
                        ctx.wide_pc = Some(wide);
                        break 'run BlockExit::WideTransfer {
                            source_bank: self.bank,
                        };
                    }
                    ctx.record_indirect_transfer(
                        self.bank.get(),
                        pc,
                        (word >> 21 & 31) as u8,
                        target,
                        (kind == Kind::JumpLink).then_some(resume),
                    );
                    if kind == Kind::Jump && ctx.is_thread_return(target) {
                        break 'run BlockExit::ThreadReturn;
                    }
                    if target & 3 != 0 {
                        let at = self.key(target);
                        if retired >= budget.get() {
                            break 'run BlockExit::Checkpoint(at);
                        }
                        retired += 1;
                        unfetched = 1;
                        break 'run BlockExit::Fault(CpuFault::instruction_address_error(at));
                    }
                }
                if matches!(kind, Kind::Call | Kind::JumpLink) {
                    break 'run BlockExit::ResolveCall {
                        source_bank: self.bank,
                        target_pc: GuestPc::new(target),
                        resume: self.key(resume),
                    };
                }
                break 'run self.transfer(target);
            }
        };
        cpi::charge_turn(base, retired - unfetched, stall);
        BlockRun::new(finalize_executable_write_exit(self.bank, exit), retired)
    }
}
