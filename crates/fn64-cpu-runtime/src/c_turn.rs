//! Block-clock host for C resident and fixed turns. Generated code borrows
//! GPRs, RDRAM and clock cells. Rust owns checked operations and typed exits.
use crate::semantic::{self, FaultSite, Step, StepFault};
use crate::{
    cpi, finalize_executable_write_exit, post_straight_instruction_exit, BankId, BlockExit,
    BlockRun, CpuFault, CpuFaultKind, ExecutionKey, GuestPc, InstructionBudget, Rdram,
    RecompContext, VerifiedTurn, WidePc,
};
use std::ops::Range;

/// Synchronous borrow used by the paired C unit only. The pointers into TLS
/// address Cell storage, never the surrounding execution state.
#[repr(C)]
pub struct Hot {
    regs: *mut u64,
    ram: *mut u8,
    tags: *mut u32,
    data_tags: *const u32,
    epoch: *mut u64,
    pages: *mut u64,
    pre_store_pages: *const u64,
    publish: extern "C-unwind" fn(u32, u32, u32, u32, u32) -> u32,
    exit: Effect,
    len: u32,
    lo: u32,
    hi: u32,
    pre_store_lo: u32,
    pre_store_hi: u32,
    cond: u32,
    stores: u32,
    pc: u32,
    budget: u32,
    completed: u32,
    turns: u32,
    stalls: u32,
    prefix: u32,
}

// An installed observer must see the committed bytes, exact instruction time,
// and all preceding fetch charges before it can request a boundary.
extern "C-unwind" fn publish(
    offset: u32,
    width: u32,
    value: u32,
    retired: u32,
    stalls: u32,
) -> u32 {
    use crate::runtime::*;
    if stalls != 0 {
        crate::charge_cpu_stall_cycles(stalls);
    }
    let before = mmio_stall_cycles();
    set_mmio_turn_retired(retired);
    publish_c_store(offset, width, value);
    with_execution(|e| {
        u32::from(
            post_instruction_boundaries_pending() || e.reads_are_observed() || !c_store_allowed(),
        ) | (u32::from(e.native_lookup_pending() || mmio_stall_cycles() != before) << 1)
    })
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
    pub hot: fn(&mut Hot),
    pub entries: Entries<'a>,
    pub costs: &'a [Cost],
    pub operation: extern "C" fn(u32, &mut [u64; 31], u32, u32) -> Effect,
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
        let range = std::mem::take(&mut ctx.provenance.local_range);
        ctx.provenance.c_runner = true;
        let pc = entry.pc.get();
        let len = mem.as_slice().len().min(crate::runtime::RDRAM_LEN) as u32 & !3;
        let fast = entry.bank == self.bank
            && pc & 3 == 0
            && ctx.in_kernel_mode()
            && self.base.wrapping_sub(0x8000_0000) < len
            && self.words.len() <= (len - (self.base - 0x8000_0000)) as usize / 4
            && !cfg!(feature = "diagnostic-targeted-checkpoint");
        if fast {
            let outcome = crate::runtime::with_execution(|e| {
                if e.reads_are_observed() || crate::runtime::post_instruction_boundaries_pending() {
                    return None;
                }
                let tags = e.clock.c_turn_tags()?;
                let (epoch, pages) = e
                    .unobserved_epochs()
                    .unwrap_or((std::ptr::null_mut(), std::ptr::null()));
                let chain = !e.native_lookup_pending() && ctx.count_is_settled();
                let mut hot = Hot {
                    regs: ctx.writable_gprs().as_mut_ptr(),
                    ram: mem.c_turn_storage().as_mut_ptr(),
                    tags: tags.cast_mut().cast(),
                    data_tags: e.clock.dcache.as_ptr().cast(),
                    epoch,
                    pages: pages.cast_mut().cast(),
                    pre_store_pages: e.pre_store_pages.as_ptr().cast(),
                    publish,
                    exit: Effect {
                        value: 0,
                        dest: 0,
                        kind: Kind::Write as u32,
                    },
                    len,
                    lo: range.start,
                    hi: if chain { range.end } else { 0 },
                    pre_store_lo: e.pre_store_lo.get(),
                    pre_store_hi: e.pre_store_hi.get(),
                    cond: u32::from(ctx.fpu_cond)
                        | (u32::from(ctx.cop0_cond) << 1)
                        | (u32::from(ctx.cop0_status & (1 << 29) != 0) << 2),
                    stores: u32::from(crate::runtime::c_store_allowed()),
                    pc,
                    budget: budget.get(),
                    completed: 0,
                    turns: 0,
                    stalls: 0,
                    prefix: 0,
                };
                (self.hot)(&mut hot);
                Some(hot)
            });
            if let Some(h) = outcome {
                if h.stalls != 0 {
                    crate::charge_cpu_stall_cycles(h.stalls);
                }
                ctx.advance_cop0_random(h.completed + h.prefix);
                if h.turns != 0 && h.prefix == 0 {
                    ctx.provenance.extra_turns = h.turns - 1;
                    return BlockRun::new(self.transfer(h.pc), h.completed);
                }
                let budget = InstructionBudget::new(h.budget).unwrap();
                if h.exit.kind >= Kind::Transfer as u32 {
                    let first = ((h.pc - self.base) / 4) as usize;
                    let last = first + h.prefix as usize - 1;
                    let stall = self.costs[last].through - self.costs[first].through
                        + u32::from(self.costs[first].own);
                    let mut retired = h.prefix;
                    let exit = self.pair_exit(
                        h.exit,
                        h.pc + 4 * (h.prefix - 2),
                        self.words[last - 1],
                        budget,
                        ctx,
                        &mut retired,
                    );
                    cpi::charge_turn(h.pc, h.prefix, stall);
                    ctx.provenance.extra_turns = h.turns;
                    return BlockRun::new(
                        finalize_executable_write_exit(self.bank, exit),
                        h.completed + retired,
                    );
                }
                if h.prefix != 0
                    && h.exit.kind == Kind::Write as u32
                    && !crate::runtime::post_instruction_boundaries_pending()
                {
                    let first = ((h.pc - self.base) / 4) as usize;
                    let more = match self.entries {
                        Entries::Resident(n) => first + (h.prefix as usize) < n,
                        Entries::Fixed(table) => h.prefix < u32::from(table[first] & 255),
                    };
                    if !more || h.prefix == h.budget {
                        let last = first + h.prefix as usize - 1;
                        let stall = self.costs[last].through - self.costs[first].through
                            + u32::from(self.costs[first].own);
                        let next = h.pc + 4 * h.prefix;
                        let exit = if more {
                            BlockExit::Checkpoint(self.key(next))
                        } else {
                            self.transfer(next)
                        };
                        cpi::charge_turn(h.pc, h.prefix, stall);
                        ctx.provenance.extra_turns = h.turns;
                        return BlockRun::new(exit, h.completed + h.prefix);
                    }
                }
                let finish =
                    || self.finish_turn(self.key(h.pc), budget, ctx, mem, h.prefix, Some(h.exit));
                let mut result = if h.completed == 0 {
                    finish()
                } else {
                    crate::with_mmio_turn(h.completed, finish)
                };
                result.instructions += h.completed;
                ctx.provenance.extra_turns = h.turns;
                return result;
            }
        }
        self.finish_turn(entry, budget, ctx, mem, 0, None)
    }

    #[inline]
    fn finish_turn(
        &self,
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        mut retired: u32,
        hot_exit: Option<Effect>,
    ) -> BlockRun {
        let base = entry.pc.get();
        let mut stall = 0;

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
                    let code = if retired != 0 {
                        VerifiedTurn::after_c_prefix()
                    } else {
                        match VerifiedTurn::begin(entry, checked, mem) {
                            Ok(code) => code,
                            Err(exit) => break 'run exit,
                        }
                    };
                    (&checked[..len], Some(code))
                }
            };
            // Remove the prefix including the incoming interlock at this entry.
            let before = self.costs[first].through - u32::from(self.costs[first].own);
            if retired != 0 {
                stall = self.costs[first + retired as usize - 1].through - before;
                let op = hot_exit.unwrap();
                let more = (retired as usize) < turn.len();
                let next = base + retired * 4;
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
                if op.kind() == Kind::Checked {
                    break 'run self.resolve(next);
                }
            }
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
                let fetched = retired;
                let exit = self.pair_exit(op, pc, word, budget, ctx, &mut retired);
                unfetched = retired - fetched;
                break 'run exit;
            }
        };
        cpi::charge_turn(base, retired - unfetched, stall);
        BlockRun::new(finalize_executable_write_exit(self.bank, exit), retired)
    }

    #[inline(always)]
    fn pair_exit(
        &self,
        op: Effect,
        pc: u32,
        word: u32,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        retired: &mut u32,
    ) -> BlockExit {
        let kind = op.kind();
        let resume = pc + 8;
        let target = op.value as u32;
        if kind == Kind::Yield {
            return BlockExit::Yield(self.key(pc));
        }
        if matches!(kind, Kind::Jump | Kind::JumpLink) {
            if let Some(wide) = WidePc::new(op.value) {
                ctx.wide_pc = Some(wide);
                return BlockExit::WideTransfer {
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
                return BlockExit::ThreadReturn;
            }
            if target & 3 != 0 {
                let at = self.key(target);
                if *retired >= budget.get() {
                    return BlockExit::Checkpoint(at);
                }
                *retired += 1;
                return BlockExit::Fault(CpuFault::instruction_address_error(at));
            }
        }
        if matches!(kind, Kind::Transfer | Kind::Call) {
            if let Some(region) = crate::execution::UnbackedFetchRegion::classify(target) {
                return BlockExit::Fault(CpuFault {
                    at: self.key(target),
                    kind: CpuFaultKind::UnbackedTransferTarget { region },
                });
            }
        }
        if matches!(kind, Kind::Call | Kind::JumpLink) {
            return BlockExit::ResolveCall {
                source_bank: self.bank,
                target_pc: GuestPc::new(target),
                resume: self.key(resume),
            };
        }
        self.transfer(target)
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
        // The same typed Status access as the dense emitter. Other COP0
        // registers retain the semantic kernel's Count/Compare and TLB paths.
        if word & 0xffe0_ffff == 0x4000_6000 && ctx.cop0_usable() {
            ctx.set_r32((word >> 16 & 31) as u8, ctx.read_cop0(12) as i32);
            ctx.advance_cop0_random(1);
            return Ok(1);
        }
        if word & 0xffe0_ffff == 0x4080_6000 && ctx.cop0_usable() {
            ctx.write_cop0_64_interior(12, ctx.r((word >> 16 & 31) as u8), retired);
            ctx.advance_cop0_random(1);
            return Ok(1);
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
        if word >> 26 == 16 {
            use crate::Instruction::*;
            match crate::decode(word) {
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
        let turn = cpi::TurnStart::generated(base);
        match semantic::execute_word_with_fetch(
            self.bank,
            site,
            word,
            retired,
            ctx,
            mem,
            Some(turn),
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
