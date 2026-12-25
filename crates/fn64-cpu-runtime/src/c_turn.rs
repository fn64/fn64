//! Block-clock host for C resident and fixed turns. Generated code borrows
//! writable GPRs and returns an effect. Memory and typed exits stay in Rust.
use crate::semantic::{self, FaultSite, Step, StepFault};
use crate::{
    cpi, finalize_executable_write_exit, post_straight_instruction_exit, BankId, BlockExit,
    BlockRun, CpuFault, CpuFaultKind, DispatchError, DispatchRun, ExecutionKey, GuestPc,
    InstructionBudget, Rdram, RecompContext, VerifiedTurn, WidePc,
};
use std::ops::{ControlFlow, Range};

/// A generated loop receives no execution authority. Its callback performs
/// the same dispatcher iteration as an unlinked turn, including admission.
pub type Chain = fn(&mut dyn FnMut() -> u32);
type Decision = Result<ControlFlow<DispatchRun, Option<(Chain, u32)>>, DispatchError>;

pub(crate) fn dispatch(
    mut step: impl FnMut(bool) -> Decision,
) -> Result<DispatchRun, DispatchError> {
    let mut decision = step(false);
    loop {
        let drive = match decision? {
            ControlFlow::Break(run) => return Ok(run),
            ControlFlow::Continue(None) => {
                decision = step(false);
                continue;
            }
            ControlFlow::Continue(Some((drive, _))) => drive,
        };
        let mut result = None;
        drive(&mut || {
            let next = step(true);
            let pc = match &next {
                Ok(ControlFlow::Continue(Some((_, pc)))) => *pc,
                _ => u32::MAX,
            };
            result = Some(next);
            pc
        });
        decision = result.expect("generated chain must attempt the linked turn");
    }
}

pub const NEEDS_COP1: u16 = 1 << 8;
pub const CHECK_NEXT: u16 = 1 << 9;

/// Prefix stalls include the interlock with the preceding word. An entry
/// starts with only its own stall. The last three bytes describe admission.
#[repr(C)]
pub struct Cost {
    through: u32,
    own: u8,
    writes: u8,
    prohibited: u8,
    checked: u8,
}

/// A write reports the size of its pure run in value. A link writes the sign-extended resume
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
    Fallthrough,
}

impl Effect {
    fn kind(&self) -> Kind {
        use Kind::*;
        [
            Write,
            Checked,
            Transfer,
            Call,
            Jump,
            JumpLink,
            Yield,
            Annul,
            Fallthrough,
        ][self.kind as usize]
    }
}

pub enum Entries<'a> {
    Fixed(&'a [u16]),
    Resident(usize),
}

pub struct Shard<'a> {
    pub bank: BankId,
    pub extent: Range<u32>,
    pub base: u32,
    pub words: &'a [u32],
    pub chain: Option<Chain>,
    pub entries: Entries<'a>,
    pub costs: &'a [Cost],
    pub operation: fn(u32, &mut [u64; 31], u32, u32) -> Effect,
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

    #[inline]
    fn effect(&self, index: usize, ctx: &mut RecompContext, limit: u32) -> Effect {
        if self.costs[index].checked != 0 {
            return Effect {
                value: 0,
                dest: 0,
                kind: Kind::Checked as u32,
            };
        }
        let cond = u32::from(ctx.fpu_cond) | (u32::from(ctx.cop0_cond) << 1);
        (self.operation)(index as u32, ctx.writable_gprs(), cond, limit)
    }

    fn check(&self, pc: u32, word: u32, at: u32, mem: &Rdram<'_>) -> Result<(), BlockExit> {
        crate::verify_precompiled_instruction_word(self.bank, GuestPc::new(pc), word, mem).map_err(
            |miss| BlockExit::ImageChanged {
                at: self.key(at),
                miss,
            },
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
            let (turn, mut code) = match self.entries {
                Entries::Resident(n) => {
                    if first >= n {
                        break 'run BlockExit::Fault(CpuFault {
                            at: entry,
                            kind: CpuFaultKind::UnmappedPc {
                                bank_start: self.base,
                                bank_end: self.base + 4 * n as u32,
                            },
                        });
                    }
                    (&self.words[first..n], None)
                }
                Entries::Fixed(turns) => {
                    let flags = turns.get(first).copied().unwrap_or(0);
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
                    let checked =
                        &self.words[first..first + len + usize::from(flags & CHECK_NEXT != 0)];
                    let code = match VerifiedTurn::begin(entry, checked, mem) {
                        Ok(code) => code,
                        Err(exit) => break 'run exit,
                    };
                    (&checked[..len], Some(code))
                }
            };
            // Remove the prefix including the incoming interlock at this entry.
            let before = self.costs[first].through - u32::from(self.costs[first].own);
            loop {
                let i = retired as usize;
                let pc = base + retired * 4;
                let word = turn[i];
                let index = first + i;
                // No host callback or clock read is possible inside a pure run.
                // At a mismatch verify just this word so the precise prefix retires.
                let mut limit = 1;
                if self.costs[index].writes > 1
                    && !cfg!(feature = "diagnostic-targeted-checkpoint")
                    && !crate::runtime::post_instruction_boundaries_pending()
                {
                    limit = u32::from(self.costs[index].writes)
                        .min(budget.get() - retired)
                        .min(turn.len() as u32 - retired);
                }
                if code.is_none() {
                    if ctx.reserves_64_bit_operations() {
                        limit = 0;
                    }
                    if limit <= 1
                        || pc.wrapping_sub(0x8000_0000)
                            > (crate::runtime::RDRAM_LEN as u32).saturating_sub(4 * limit)
                        || !mem.holds_words(pc - 0x8000_0000, &turn[i..i + limit as usize])
                    {
                        limit = limit.min(1);
                        if let Err(exit) = self.check(pc, word, pc, mem) {
                            break 'run exit;
                        }
                    }
                }
                let op = self.effect(index, ctx, limit);
                let kind = op.kind();
                let pair = !matches!(kind, Kind::Write | Kind::Checked);
                if pair && code.is_none() {
                    if word >> 26 == 17 && ctx.cop0_status & (1 << 29) == 0 {
                        retired += 1;
                        break 'run BlockExit::Fault(semantic::coprocessor_unusable(
                            self.bank,
                            FaultSite::straight(pc),
                            1,
                        ));
                    }
                    let slot = self.words.get(index + 1).unwrap_or_else(|| {
                        panic!("control transfer at {pc:#010X} has no admitted delay slot")
                    });
                    if kind != Kind::Annul {
                        if let Err(exit) = self.check(pc + 4, *slot, pc, mem) {
                            break 'run exit;
                        }
                    }
                }
                if pair
                    && !budget.can_fit(retired, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
                {
                    break 'run BlockExit::Checkpoint(self.key(pc));
                }
                stall = self.costs[index].through - before;
                let straight = Straight {
                    bank: self.bank,
                    base,
                    retired,
                    pair,
                    resident: code.is_none(),
                    stall: self.costs[index + usize::from(pair)].through - before,
                };
                if !pair {
                    let count = match straight.execute(op, word, ctx, mem) {
                        Ok(count) => count,
                        Err((exit, attempted)) => {
                            retired += attempted;
                            break 'run exit;
                        }
                    };
                    retired += count;
                    if count > 1 {
                        stall = self.costs[first + retired as usize - 1].through - before;
                    }
                    let next = pc + 4 * count;
                    let more = (retired as usize) < turn.len();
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
                        && code.as_mut().is_some_and(|code| {
                            !code.rest_unchanged(GuestPc::new(next), turn, retired, mem)
                        })
                    {
                        break 'run self.resolve(next);
                    }
                    continue;
                }
                if code.is_none() && word >> 26 == 16 && !ctx.cop0_usable() {
                    stall = if i == 0 {
                        0
                    } else {
                        self.costs[index - 1].through - before
                    };
                    retired += 1;
                    break 'run BlockExit::Fault(semantic::coprocessor_unusable(
                        self.bank,
                        FaultSite::straight(pc),
                        0,
                    ));
                }
                let slot = self.words[index + 1];
                stall = self.costs[index + 1].through - before;
                if code.is_none() && self.costs[index + 1].prohibited != 0 {
                    let chain = crate::run_jump_chain(
                        self.key(pc),
                        [word, slot],
                        retired,
                        budget,
                        ctx,
                        mem,
                    );
                    unfetched = chain.instructions.saturating_sub(retired + 2);
                    retired = chain.instructions;
                    break 'run chain.exit;
                }
                let resume = pc + 8;
                ctx.advance_cop0_random(1);
                ctx.set_r32(op.dest as u8, resume as i32);
                if kind == Kind::Annul {
                    ctx.advance_cop0_random(1);
                } else {
                    let slot_limit = u32::from(code.is_some() || !ctx.reserves_64_bit_operations());
                    let delay = self.effect(first + i + 1, ctx, slot_limit);
                    if let Err((exit, attempted)) = straight.execute(delay, slot, ctx, mem) {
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
                if matches!(kind, Kind::Transfer | Kind::Call) {
                    if let Some(region) = crate::execution::UnbackedFetchRegion::classify(target) {
                        break 'run BlockExit::Fault(CpuFault {
                            at: self.key(target),
                            kind: CpuFaultKind::UnbackedTransferTarget { region },
                        });
                    }
                }
                if matches!(kind, Kind::Call | Kind::JumpLink) {
                    break 'run BlockExit::ResolveCall {
                        source_bank: self.bank,
                        target_pc: GuestPc::new(target),
                        resume: self.key(resume),
                    };
                }
                if matches!(kind, Kind::Transfer | Kind::Fallthrough | Kind::Annul) {
                    let len = match self.entries {
                        Entries::Fixed(table) => table.len(),
                        Entries::Resident(n) => n,
                    };
                    if target.wrapping_sub(self.base) / 4 < len as u32 {
                        ctx.provenance.local_chain = self.chain;
                    }
                }
                break 'run self.transfer(target);
            }
        };
        cpi::charge_turn(base, retired - unfetched, stall);
        BlockRun::new(finalize_executable_write_exit(self.bank, exit), retired)
    }
}

/// The same translated, observed accessors as the dense emitter. Leave
/// unaligned words to the semantic kernel for exception precedence.
#[inline]
fn integer_access(
    word: u32,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    retired: u32,
) -> Option<Result<(), crate::DataAccessError>> {
    let op = word >> 26;
    if !matches!(op, 32 | 33 | 35 | 36 | 37 | 40 | 41 | 43) {
        return None;
    }
    let address = Rdram::eff_addr(ctx.r((word >> 21 & 31) as u8), word as i16);
    let rt = (word >> 16 & 31) as u8;
    if address & u64::from(op & 3) != 0 {
        return None;
    }
    crate::runtime::set_mmio_turn_retired(retired);
    Some(match op {
        32 => mem
            .try_load_b_translated(ctx, address)
            .map(|x| ctx.set_r(rt, x as u64)),
        33 => mem
            .try_load_h_translated(ctx, address)
            .map(|x| ctx.set_r(rt, x as u64)),
        35 => mem
            .try_load_w_translated(ctx, address)
            .map(|x| ctx.set_r32(rt, x)),
        36 => mem
            .try_load_bu_translated(ctx, address)
            .map(|x| ctx.set_r(rt, x as u64)),
        37 => mem
            .try_load_hu_translated(ctx, address)
            .map(|x| ctx.set_r(rt, x as u64)),
        40 => mem.try_store_b_translated(ctx, address, ctx.r_u32(rt)),
        41 => mem.try_store_h_translated(ctx, address, ctx.r_u32(rt)),
        43 => mem.try_store_w_translated(ctx, address, ctx.r_u32(rt)),
        _ => unreachable!(),
    })
}

struct Straight {
    bank: BankId,
    base: u32,
    retired: u32,
    pair: bool,
    resident: bool,
    stall: u32,
}

impl Straight {
    #[inline(always)]
    fn execute(
        &self,
        effect: Effect,
        word: u32,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> Result<u32, (BlockExit, u32)> {
        let Self {
            base,
            retired,
            pair,
            ..
        } = *self;
        let pc = base + retired * 4;
        if effect.kind() == Kind::Write {
            ctx.advance_cop0_random(effect.value as u32);
            return Ok(effect.value as u32);
        }
        if let Some(access) = integer_access(word, ctx, mem, retired) {
            return match access {
                Ok(()) => {
                    ctx.advance_cop0_random(1);
                    Ok(1)
                }
                Err(error) => {
                    let attempted = if error.is_architectural_exception() {
                        1 + u32::from(pair)
                    } else {
                        0
                    };
                    let fault = CpuFault {
                        at: ExecutionKey::new(self.bank, GuestPc::new(pc + 4 * u32::from(pair))),
                        kind: error.into_cpu_fault_kind(GuestPc::new(pc), pair),
                    };
                    Err((BlockExit::Fault(fault), attempted))
                }
            };
        }

        self.checked(word, ctx, mem)
    }

    #[inline(never)]
    fn checked(
        &self,
        word: u32,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> Result<u32, (BlockExit, u32)> {
        let Self {
            base,
            retired,
            pair,
            ..
        } = *self;
        let pc = base + retired * 4;
        let site = if pair {
            FaultSite::in_slot(pc + 4, pc)
        } else {
            FaultSite::straight(pc)
        };
        let fetched = retired + if pair { 2 } else { 1 };
        let mut offset = retired;
        if word >> 26 == 16 {
            use crate::Instruction::*;
            match crate::decode(word) {
                Mfc0 { .. } | Dmfc0 { .. } if pair => offset = fetched,
                Mtc0 { rt, cop0d: 9 } | Dmtc0 { rt, cop0d: 9 }
                    if ctx.cop0_usable()
                        && !(word >> 21 & 31 == 5 && ctx.reserves_64_bit_operations()) =>
                {
                    ctx.write_cop0_count_native(
                        ctx.r(rt),
                        retired,
                        self.stall + cpi::peek_turn_fetch_cost(base, fetched),
                    );
                    ctx.advance_cop0_random(1);
                    return Ok(1);
                }
                _ => {}
            }
        }
        let fetch = cpi::TurnStart::generated(base);
        match semantic::execute_word_with_fetch(
            self.bank,
            site,
            word,
            offset,
            ctx,
            mem,
            Some(fetch),
        ) {
            Ok(Step::Fallthrough { .. }) => {
                if self.resident
                    && matches!(word >> 26, 0 | 1)
                    && semantic::classify_trap(crate::decode(word), ctx).is_some()
                {
                    ctx.advance_cop0_random(1);
                }
                Ok(1)
            }
            Ok(Step::Exit { exit, retired }) => Err((exit, retired)),
            Err(StepFault::Cpu { fault, attempted }) => Err((BlockExit::Fault(fault), attempted)),
            Err(StepFault::Unsupported(op)) if self.resident => {
                use crate::Instruction::*;
                match op.instruction {
                    Lwc2 { .. } | Ldc2 { .. } | Swc2 { .. } | Sdc2 { .. } => {
                        crate::trap_unsupported(
                            "COP2 load or store in recompiled code is not modeled",
                        )
                    }
                    instr => crate::trap_unsupported(format!(
                        "unsupported resident instruction {instr:?} at {:?}",
                        op.at
                    )),
                }
            }
            Err(StepFault::Unsupported(op)) => Err((BlockExit::Fault(op.into_cpu_fault()), 0)),
        }
    }
}
