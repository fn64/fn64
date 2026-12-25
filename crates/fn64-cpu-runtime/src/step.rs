//! One instruction at a time, for the exact issue clock (#1087).
//!
//! A block charges its stalls when it exits. Here the caller pays a word's
//! stalls first and runs it afterwards, so every event due in between can be
//! committed on its own cycle. Both CPU lanes step through this code.
//!
//! A branch and its slot are two words. The branch retires with its link
//! written and leaves a [`PendingSlot`]. The slot's word spends it, or the
//! caller drops it when an interrupt takes the slot's place.

use crate::semantic::{self, FaultSite, Step, StepFault};
use crate::{
    cpi, decode, BankId, BlockExit, BlockRun, CpuFault, CpuFaultKind, DynamicMappedErrorV1,
    ExecutionKey, GuestPc, Instruction, InstructionFetchSite, Rdram, RecompContext,
};

/// A word read at the start of its step. It keeps that value even if a device
/// overwrites its memory while the step waits.
#[derive(Clone, Copy, Debug)]
pub struct SteppedWord {
    bank: BankId,
    slot: Option<PendingSlot>,
    pc: GuestPc,
    physical: u32,
    word: u32,
    instruction: Instruction,
}

/// What a word that ran leads to.
#[derive(Clone, Copy, Debug)]
pub enum Stepped {
    Done(BlockRun),
    /// A branch retired. Its slot is the next word.
    Branch(PendingSlot),
}

/// A branch that has retired and whose slot has not run.
#[derive(Clone, Copy, Debug)]
pub struct PendingSlot {
    at: ExecutionKey,
    word: u32,
    /// Fixed by the branch: its slot may write the registers it read.
    target: GuestPc,
    /// The branch linked and was taken.
    call: bool,
    /// The register JR or JALR read its target from.
    register: Option<u8>,
    annulled: bool,
}

impl PendingSlot {
    /// Where an exception in the slot returns to.
    pub fn branch(&self) -> ExecutionKey {
        self.at
    }

    /// Where the branch goes once its slot has passed.
    pub fn target(&self) -> GuestPc {
        self.target
    }

    /// A branch-likely that was not taken. Its slot passes without running.
    pub fn annulled(&self) -> bool {
        self.annulled
    }

    /// Bring an annulled slot's line in and return the cycles that takes. A
    /// slot that cannot be fetched costs nothing: the annul drops the fault.
    pub fn annulled_refill(&self, ctx: &RecompContext, mem: &Rdram<'_>) -> u32 {
        SteppedWord::fetch_slot(ctx, mem, *self).map_or(0, |word| word.refill())
    }

    /// Let the annulled slot pass and return what follows it.
    pub fn annul(self, ctx: &mut RecompContext) -> BlockRun {
        ctx.advance_cop0_random(1);
        cpi::retire_transfer(self.word);
        BlockRun::new(self.leave(ctx), 1)
    }

    fn leave(self, ctx: &mut RecompContext) -> BlockExit {
        let Self {
            at,
            target,
            call,
            register,
            ..
        } = self;
        let resume = after_slot(at.pc);
        if let Some(register) = register {
            let link = call.then_some(resume.get());
            ctx.record_indirect_transfer(at.bank.get(), at.pc.get(), register, target.get(), link);
            if link.is_none() && ctx.is_thread_return(target.get()) {
                return BlockExit::ThreadReturn;
            }
        }
        // A target that cannot be fetched faults there, not in the call.
        if call && target.is_instruction_aligned() {
            return BlockExit::ResolveCall {
                source_bank: at.bank,
                target_pc: target,
                resume: ExecutionKey::new(at.bank, resume),
            };
        }
        BlockExit::Checkpoint(ExecutionKey::new(at.bank, target))
    }
}

fn after_slot(branch: GuestPc) -> GuestPc {
    GuestPc::new(branch.get().wrapping_add(8))
}

impl SteppedWord {
    /// Translate and read the word at `at`. Changes nothing.
    pub fn fetch(ctx: &RecompContext, mem: &Rdram<'_>, at: ExecutionKey) -> Result<Self, CpuFault> {
        let site = InstructionFetchSite::primary(at.pc);
        Self::read(ctx, mem, at.bank, site, None)
    }

    /// [`Self::fetch`] for a slot. A fault names the branch.
    pub fn fetch_slot(
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        slot: PendingSlot,
    ) -> Result<Self, CpuFault> {
        let site = InstructionFetchSite::delay_slot(slot.at.pc);
        Self::read(ctx, mem, slot.at.bank, site, Some(slot))
    }

    fn read(
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        bank: BankId,
        site: InstructionFetchSite,
        slot: Option<PendingSlot>,
    ) -> Result<Self, CpuFault> {
        let live = match crate::fetch::snapshot_live_instruction(ctx, mem, bank, site) {
            Ok(live) => live,
            Err(DynamicMappedErrorV1::Fetch { fault, .. }) => return Err(fault),
            Err(error) => unreachable!("reading a live word admits nothing: {error}"),
        };
        Ok(Self {
            bank,
            slot,
            pc: site.pc(),
            physical: live.physical_address,
            word: live.word,
            instruction: decode(live.word),
        })
    }

    /// Bring the word's line in and return the cycles it waits before it
    /// runs: refill, interlock with the last executed word, own latency.
    /// They are added up; UM 4.7.3 lets some of them overlap. An exception of
    /// the EX stage comes before the last two (UM 4.7.7).
    pub fn issue(&self, ctx: &RecompContext) -> u32 {
        let refill = self.refill();
        if semantic::raises_before_stalls(self.instruction, ctx) {
            return refill;
        }
        refill + cpi::instruction_stall(cpi::predecessor(), self.word)
    }

    /// Whether the word would raise an exception of its own. Changes nothing.
    pub fn raises(&self, ctx: &RecompContext, mem: &mut Rdram<'_>) -> bool {
        semantic::raises(self.word, ctx, mem)
    }

    fn refill(&self) -> u32 {
        cpi::block_fetch_cost(self.pc.get(), self.physical, 1)
    }

    /// Run the word in the current cycle. A device access happens in that
    /// cycle; the stall it causes stays booked for the caller to take.
    pub fn execute(self, ctx: &mut RecompContext, mem: &mut Rdram<'_>) -> Stepped {
        let Self {
            bank,
            slot,
            pc,
            word,
            instruction,
            ..
        } = self;
        let at = ExecutionKey::new(bank, pc);
        ctx.provenance = Default::default();
        if instruction.has_delay_slot() {
            let taken = match slot {
                None => branch(at, word, instruction, ctx),
                // The block lanes run no branch in a slot either.
                Some(_) => Err(CpuFault {
                    at,
                    kind: CpuFaultKind::UnsupportedInstruction { word },
                }),
            };
            return match taken {
                Ok(slot) => Stepped::Branch(slot),
                Err(fault) => Stepped::Done(BlockRun::new(BlockExit::Fault(fault), 1)),
            };
        }
        let site = slot.map_or(FaultSite::straight(pc.get()), |slot| {
            FaultSite::delay_slot(slot.at.pc.get())
        });
        let (exit, attempted) = match semantic::execute_word_at(bank, site, word, 0, ctx, mem) {
            Ok(Step::Fallthrough { next, retired }) => {
                let exit = match slot {
                    Some(slot) => {
                        cpi::retire_transfer(word);
                        slot.leave(ctx)
                    }
                    None => {
                        cpi::retire_straight(word);
                        BlockExit::Checkpoint(ExecutionKey::new(bank, GuestPc::new(next)))
                    }
                };
                (exit, retired)
            }
            // ERET.
            Ok(Step::Exit { exit, retired }) => (exit, retired),
            Err(StepFault::Cpu { fault, attempted }) => {
                let branch = slot.map(|slot| slot.at.pc.get());
                semantic::report_memory_fault(ctx, fault, instruction, branch);
                // The branch has been counted already.
                (BlockExit::Fault(fault), attempted.min(1))
            }
            Err(StepFault::Unsupported(op)) => (BlockExit::Fault(op.into_cpu_fault()), 0),
        };
        let exit = crate::execution::finish_stepped_word(at, exit);
        Stepped::Done(BlockRun::new(exit, attempted))
    }
}

/// Run a branch or jump without its slot.
fn branch(
    at: ExecutionKey,
    word: u32,
    instruction: Instruction,
    ctx: &mut RecompContext,
) -> Result<PendingSlot, CpuFault> {
    use Instruction::*;
    if let Some(unit) = semantic::unusable_coprocessor(instruction, ctx) {
        return Err(semantic::coprocessor_unusable(
            at.bank,
            FaultSite::straight(at.pc.get()),
            unit,
        ));
    }
    let after = after_slot(at.pc).get();
    let (target, call, register, annulled) = match instruction {
        Jr { rs } => (ctx.r_u32(rs), false, Some(rs), false),
        Jalr { rd, rs } => {
            let target = ctx.r_u32(rs);
            ctx.set_r32(rd, after as i32);
            (target, true, Some(rs), false)
        }
        _ => {
            // J and JAL carry no condition.
            let taken = semantic::branch_condition(&instruction, ctx).unwrap_or(true);
            let target = semantic::branch_target(&instruction, at.pc.get())
                .expect("every other branch has a static target");
            let links = matches!(
                instruction,
                Jal { .. } | Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. }
            );
            if links {
                ctx.set_r32(31, after as i32);
            }
            (
                if taken { target } else { after },
                links && taken,
                None,
                !taken && instruction.is_branch_likely(),
            )
        }
    };
    ctx.advance_cop0_random(1);
    cpi::retire_straight(word);
    Ok(PendingSlot {
        at,
        word,
        target: GuestPc::new(target),
        call,
        register,
        annulled,
    })
}
