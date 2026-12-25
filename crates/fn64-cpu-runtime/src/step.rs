//! One instruction at a time, for the exact issue clock (#1087).
//!
//! A block charges its stalls when it exits. Here the caller pays a word's
//! stalls first and runs it afterwards, so every event due in between can be
//! committed on its own cycle. Both CPU lanes step through this code.
//!
//! A branch and its slot are two words. The branch retires with its link
//! written and leaves a [`PendingSlot`]. The slot's word spends it, or the
//! caller drops it when an interrupt takes the slot's place. If that word is
//! another branch, its slot is where the first one goes
//! (`docs/HARDWARE-AMBIGUITY.md`, entry 41).
//!
//! Code at an address that no [`GuestPc`] names ([`WidePc`]) runs here on both
//! clocks. No other lane holds it.
//!
//! A build without a live lane has only the branch, for a slot that its compiled
//! code cannot fetch.

#![cfg_attr(
    not(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")),
    allow(dead_code)
)]

use crate::semantic::{self, FaultSite};
use crate::{
    cpi, decode, BankId, BlockExit, BlockRun, CpuFault, ExecutionKey, GuestPc, Instruction,
    RecompContext, WidePc,
};
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::{
    semantic::{Step, StepFault},
    DynamicMappedErrorV1, InstructionFetchSite, Rdram,
};

/// Where an instruction is, with all 64 bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeAddress(u64);

impl CodeAddress {
    pub fn new(address: u64) -> Self {
        Self(address)
    }

    /// The instruction that the CPU is at, where `pc` is its low word.
    pub fn current(ctx: &RecompContext, pc: GuestPc) -> Self {
        Self(ctx.wide_pc.map_or(pc.sign_extended(), WidePc::get))
    }

    pub fn get(self) -> u64 {
        self.0
    }

    /// The address itself, unless [`Self::wide`] gives one.
    pub fn low(self) -> GuestPc {
        GuestPc::new(self.0 as u32)
    }

    pub fn wide(self) -> Option<WidePc> {
        WidePc::new(self.0)
    }

    /// As in the lanes for 32-bit code, KUSEG runs on into KSEG0.
    pub(crate) fn plus(self, bytes: i32) -> Self {
        Self(match self.wide() {
            Some(wide) => wide.get().wrapping_add_signed(bytes.into()),
            None => GuestPc::new((self.0 as u32).wrapping_add(bytes as u32)).sign_extended(),
        })
    }

    /// Whether the fetch bypasses the instruction cache: KSEG1, or the uncached
    /// part of XKPHYS.
    fn uncached(self) -> bool {
        const XKPHYS_UNCACHED: u64 = 0b10_010;
        match self.wide() {
            Some(wide) => wide.get() >> 59 == XKPHYS_UNCACHED,
            None => cpi::fetch_is_uncached(self.0 as u32),
        }
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    pub(crate) fn fetch_cost(self, physical: u32) -> u32 {
        if self.uncached() {
            cpi::UNCACHED_FETCH_EXTRA_CYCLES
        } else {
            cpi::cached_fetch_cost(self.0 as u32, physical)
        }
    }

    /// Go on here behind `bank`.
    pub fn enter(self, bank: BankId, ctx: &mut RecompContext) -> BlockExit {
        ctx.wide_pc = self.wide();
        if ctx.wide_pc.is_some() {
            BlockExit::WideTransfer { source_bank: bank }
        } else {
            BlockExit::Checkpoint(ExecutionKey::new(bank, self.low()))
        }
    }
}

/// A word read at the start of its step. It keeps that value even if a device
/// overwrites its memory while the step waits.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug)]
pub struct SteppedWord {
    bank: BankId,
    slot: Option<PendingSlot>,
    pc: CodeAddress,
    physical: u32,
    /// Whether the fetch goes through the instruction cache.
    cached: bool,
    word: u32,
    instruction: Instruction,
}

/// What a word that ran leads to.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug)]
pub enum Stepped {
    Done(BlockRun),
    /// A branch retired. Its slot is the next word.
    Branch(PendingSlot),
}

/// A branch that has retired and whose slot has not run.
#[derive(Clone, Copy, Debug)]
pub struct PendingSlot {
    bank: BankId,
    branch: CodeAddress,
    word: u32,
    /// Behind the branch, unless the branch is itself in a slot.
    slot: CodeAddress,
    /// Fixed by the branch: its slot may write the registers it read.
    target: CodeAddress,
    /// The branch linked and was taken.
    call: bool,
    /// The register JR or JALR read its target from.
    register: Option<u8>,
    annulled: bool,
}

impl PendingSlot {
    /// Where an exception in the slot returns to.
    pub fn branch(&self) -> CodeAddress {
        self.branch
    }

    /// Where its slot is.
    pub fn slot(&self) -> CodeAddress {
        self.slot
    }

    pub(crate) fn fault_site(&self) -> FaultSite {
        FaultSite::in_slot(self.slot.low().get(), self.branch.low().get())
    }

    /// Where the branch goes once its slot has passed.
    pub fn target(&self) -> CodeAddress {
        self.target
    }

    /// A branch-likely that was not taken. Its slot passes without running.
    pub fn annulled(&self) -> bool {
        self.annulled
    }

    /// Bring an annulled slot's line in and return the cycles that takes. A
    /// slot that cannot be fetched costs nothing: the annul drops the fault.
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    pub fn annulled_refill(&self, ctx: &RecompContext, mem: &Rdram<'_>) -> u32 {
        SteppedWord::fetch_slot(ctx, mem, *self).map_or(0, |word| word.refill(mem))
    }

    /// Let the annulled slot pass and return what follows it.
    pub fn annul(self, ctx: &mut RecompContext) -> BlockRun {
        ctx.advance_cop0_random(1);
        cpi::retire_transfer(self.word);
        BlockRun::new(self.leave(ctx), 1)
    }

    pub(crate) fn leave(self, ctx: &mut RecompContext) -> BlockExit {
        let Self {
            bank,
            branch,
            slot,
            target,
            call,
            register,
            ..
        } = self;
        let next = target.enter(bank, ctx);
        if target.wide().is_some() {
            return next;
        }
        let (target_pc, resume) = (target.low(), slot.plus(4));
        if let Some(register) = register {
            let (from, link) = (branch.low().get(), call.then_some(resume.low().get()));
            ctx.record_indirect_transfer(bank.get(), from, register, target_pc.get(), link);
            if link.is_none() && ctx.is_thread_return(target_pc.get()) {
                return BlockExit::ThreadReturn;
            }
        }
        // A target that cannot be fetched faults there, not in the call. The host
        // cannot come back to a wide address, so it does not take a call from one.
        if call && target_pc.is_instruction_aligned() && resume.wide().is_none() {
            return BlockExit::ResolveCall {
                source_bank: bank,
                target_pc,
                resume: ExecutionKey::new(bank, resume.low()),
            };
        }
        next
    }
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl SteppedWord {
    #[inline]
    pub const fn pc(&self) -> CodeAddress {
        self.pc
    }

    #[inline]
    pub const fn physical(&self) -> u32 {
        self.physical
    }

    #[inline]
    pub const fn word(&self) -> u32 {
        self.word
    }

    /// Translate and read the word at `pc`. Changes nothing.
    pub fn fetch(
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        bank: BankId,
        pc: CodeAddress,
    ) -> Result<Self, CpuFault> {
        let site = InstructionFetchSite::primary(pc.low());
        Self::read(ctx, mem, bank, site, pc, None)
    }

    /// [`Self::fetch`] for a slot. A fault names the branch.
    pub fn fetch_slot(
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        slot: PendingSlot,
    ) -> Result<Self, CpuFault> {
        let site = InstructionFetchSite::DelaySlot {
            branch_pc: slot.branch.low(),
            pc: slot.slot.low(),
        };
        Self::read(ctx, mem, slot.bank, site, slot.slot, Some(slot))
    }

    fn read(
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        bank: BankId,
        site: InstructionFetchSite,
        pc: CodeAddress,
        slot: Option<PendingSlot>,
    ) -> Result<Self, CpuFault> {
        let live = match crate::fetch::snapshot_live_word(ctx, mem, bank, site, pc) {
            Ok(live) => live,
            Err(DynamicMappedErrorV1::Fetch { fault, .. }) => return Err(fault),
            Err(error) => unreachable!("reading a live word admits nothing: {error}"),
        };
        let physical = live.physical_address;
        let (cached, word) = crate::primary_cache::with_exact(|caches| {
            let Some(caches) = caches else {
                return (!pc.uncached(), live.word);
            };
            let cached = ctx.cached_fetch_address(pc.get()).is_some();
            let in_line = physical ^ ctx.re_xor(4) as u32;
            let held = cached.then(|| caches.code_word(pc.low().get(), in_line)).flatten();
            (cached, held.unwrap_or(live.word))
        });
        Ok(Self {
            bank,
            slot,
            pc,
            physical,
            cached,
            word,
            instruction: decode(word),
        })
    }

    /// Bring the word's line in and return the cycles it waits before it
    /// runs: refill, interlock with the last executed word, own latency.
    /// They are added up; UM 4.7.3 lets some of them overlap. An exception of
    /// the EX stage comes before the last two (UM 4.7.7).
    pub fn issue(&self, ctx: &RecompContext, mem: &Rdram<'_>) -> u32 {
        let refill = self.refill(mem);
        if semantic::raises_before_stalls(self.instruction, ctx) {
            return refill;
        }
        refill + cpi::instruction_stall(cpi::predecessor(), self.word)
    }

    /// Whether the word would raise an exception of its own. Changes nothing.
    pub fn raises(&self, ctx: &RecompContext, mem: &mut Rdram<'_>) -> bool {
        semantic::raises(self.word, ctx, mem)
    }

    fn refill(&self, mem: &Rdram<'_>) -> u32 {
        if !self.cached {
            return cpi::UNCACHED_FETCH_EXTRA_CYCLES;
        }
        let va = self.pc.low().get();
        let cycles = cpi::cached_fetch_cost(va, self.physical);
        if cycles != 0 {
            crate::primary_cache::with_exact(|caches| {
                if let Some(caches) = caches {
                    caches.fill_code(va, self.physical, mem);
                }
            });
        }
        cycles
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
        let at = ExecutionKey::new(bank, pc.low());
        ctx.provenance = Default::default();
        // Where an exception in this word returns to.
        ctx.wide_pc = slot.map_or(pc, |slot| slot.branch).wide();
        if instruction.has_delay_slot() {
            return match branch(bank, pc, slot, word, instruction, ctx) {
                Ok(pending) => {
                    ctx.wide_pc = pc.wide();
                    cpi::retire_straight(word);
                    Stepped::Branch(pending)
                }
                Err(fault) => Stepped::Done(BlockRun::new(BlockExit::Fault(fault), 1)),
            };
        }
        let site = slot.map_or(FaultSite::straight(at.pc.get()), |slot| slot.fault_site());
        let (exit, attempted) = match execute_ordinary(bank, site, word, ctx, mem) {
            Ok(Step::Fallthrough { retired, .. }) => {
                let exit = match slot {
                    Some(slot) => {
                        cpi::retire_transfer(word);
                        slot.leave(ctx)
                    }
                    None => {
                        cpi::retire_straight(word);
                        pc.plus(4).enter(bank, ctx)
                    }
                };
                (exit, retired)
            }
            // ERET.
            Ok(Step::Exit { exit, retired }) => (exit, retired),
            Err(StepFault::Cpu { fault, attempted }) => {
                let branch = slot.map(|slot| slot.branch.low().get());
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

/// Run a word that is no branch, through the exact caches if this run has them.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
fn execute_ordinary(
    bank: BankId,
    site: FaultSite,
    word: u32,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> Result<Step, StepFault> {
    crate::primary_cache::with_exact(|caches| match caches {
        Some(caches) => {
            semantic::execute_cached_word_at(bank, site, word, ctx, &mut caches.before(mem))
        }
        None => semantic::execute_word_at(bank, site, word, 0, ctx, mem),
    })
}

/// Run the branch at `pc` whose slot raises `missing` as it is fetched. The
/// branch is the older of the two, so it links, and an exception of its own
/// comes first. If it annuls the slot, nothing is raised and it goes on.
///
/// The error is the fault and the instructions attempted.
pub(crate) fn branch_with_missing_slot(
    bank: BankId,
    pc: CodeAddress,
    word: u32,
    missing: CpuFault,
    ctx: &mut RecompContext,
) -> Result<BlockExit, (CpuFault, u32)> {
    let pending = branch(bank, pc, None, word, decode(word), ctx).map_err(|fault| (fault, 1))?;
    if !pending.annulled {
        return Err((missing, 2));
    }
    ctx.advance_cop0_random(1);
    Ok(match pending.leave(ctx) {
        BlockExit::Checkpoint(next) => BlockExit::ResolveTransfer {
            source_bank: bank,
            target_pc: next.pc,
        },
        wide => wide,
    })
}

/// Run a branch or jump without its slot. `pending` is the branch whose slot
/// it is in. Its offset, its link and the way past it count from its own slot.
pub(crate) fn branch(
    bank: BankId,
    pc: CodeAddress,
    pending: Option<PendingSlot>,
    word: u32,
    instruction: Instruction,
    ctx: &mut RecompContext,
) -> Result<PendingSlot, CpuFault> {
    use Instruction::*;
    if let Some(unit) = semantic::unusable_coprocessor(instruction, ctx) {
        let site = pending.map_or(FaultSite::straight(pc.low().get()), |pending| {
            pending.fault_site()
        });
        return Err(semantic::coprocessor_unusable(bank, site, unit));
    }
    let slot = pending.map_or(pc.plus(4), |pending| pending.target);
    let after = slot.plus(4);
    let (target, call, register, annulled) = match instruction {
        Jr { rs } => (CodeAddress(ctx.r(rs)), false, Some(rs), false),
        Jalr { rd, rs } => {
            let target = CodeAddress(ctx.r(rs));
            ctx.set_r(rd, after.0);
            (target, true, Some(rs), false)
        }
        _ => {
            // J and JAL carry no condition.
            let taken = semantic::branch_condition(&instruction, ctx).unwrap_or(true);
            // As if the slot were at 0: an offset, or the low bits of the target.
            let from_slot = semantic::branch_target(&instruction, 0u32.wrapping_sub(4))
                .expect("every other branch has a static target");
            let target = match instruction {
                J { .. } | Jal { .. } => CodeAddress(slot.0 & !0x0fff_ffff | u64::from(from_slot)),
                _ => slot.plus(from_slot as i32),
            };
            let links = matches!(
                instruction,
                Jal { .. } | Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. }
            );
            if links {
                ctx.set_r(31, after.0);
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
    Ok(PendingSlot {
        bank,
        branch: pc,
        word,
        slot,
        target,
        call,
        register,
        annulled,
    })
}
