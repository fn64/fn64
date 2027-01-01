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
    with_execution(|e| {
        if stalls != 0 {
            e.charge_cpu_stall_cycles(stalls);
        }
        let before = e.stall_cycles.get();
        e.set_retired_in_turn(retired);
        publish_c_store_in(e, offset, width, value);
        let native_stop = !e.local_native_images_disjoint.get() && e.native_lookup_pending();
        u32::from(
            e.post_instruction_boundaries_pending() || e.reads_are_observed() || !c_store_allowed(),
        ) | (u32::from(native_stop || e.stall_cycles.get() != before) << 1)
    })
}

pub const NEEDS_COP1: u16 = 1 << 8;
pub const CHECK_NEXT: u16 = 1 << 9;

/// Prefix stalls include the interlock with the preceding word. An entry
/// starts with only its own stall. The last three bytes describe admission.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Cost {
    through: u32,
    own: u8,
    writes: u8,
    prohibited: u8,
    checked: u8,
}

impl Cost {
    pub const fn new(through: u32, own: u8, writes: u8, prohibited: u8, checked: u8) -> Self {
        Self {
            through,
            own,
            writes,
            prohibited,
            checked,
        }
    }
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

    fn run_with_range(
        &self,
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        range: Range<u32>,
    ) -> BlockRun {
        ctx.provenance.c_runner = true;
        ctx.provenance.turn_used_c_runner = true;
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
                if e.reads_are_observed() || e.post_instruction_boundaries_pending() {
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
                if hot.stalls != 0 {
                    e.charge_cpu_stall_cycles(hot.stalls);
                    hot.stalls = 0;
                }
                if hot.turns != 0 && hot.prefix == 0 {
                    return Some((hot, HotFinish::Transfer));
                }
                if hot.exit.kind >= Kind::Transfer as u32 {
                    let first = ((hot.pc - self.base) / 4) as usize;
                    let last = first + hot.prefix as usize - 1;
                    let stall = self.costs[last].through - self.costs[first].through
                        + u32::from(self.costs[first].own);
                    let owed = stall + e.clock.fetch_at_exit(hot.pc, hot.pc & 0x1FFF_FFFF, hot.prefix);
                    if owed != 0 {
                        e.charge_cpu_stall_cycles(owed);
                    }
                    return Some((hot, HotFinish::PairExit));
                }
                if hot.prefix != 0
                    && hot.exit.kind == Kind::Write as u32
                    && !e.post_instruction_boundaries_pending()
                {
                    let first = ((hot.pc - self.base) / 4) as usize;
                    let more = match self.entries {
                        Entries::Resident(n) => first + (hot.prefix as usize) < n,
                        Entries::Fixed(table) => hot.prefix < u32::from(table[first] & 255),
                    };
                    if !more || hot.prefix == hot.budget {
                        let last = first + hot.prefix as usize - 1;
                        let stall = self.costs[last].through - self.costs[first].through
                            + u32::from(self.costs[first].own);
                        let owed =
                            stall + e.clock.fetch_at_exit(hot.pc, hot.pc & 0x1FFF_FFFF, hot.prefix);
                        if owed != 0 {
                            e.charge_cpu_stall_cycles(owed);
                        }
                        return Some((hot, HotFinish::Straight { more }));
                    }
                }
                Some((hot, HotFinish::FinishTurn))
            });
            if let Some((h, finish)) = outcome {
                ctx.advance_cop0_random(h.completed + h.prefix);
                match finish {
                    HotFinish::Transfer => {
                        ctx.provenance.extra_turns = h.turns - 1;
                        return BlockRun::new(self.transfer(h.pc), h.completed);
                    }
                    HotFinish::PairExit => {
                        let budget = InstructionBudget::new(h.budget).unwrap();
                        let first = ((h.pc - self.base) / 4) as usize;
                        let last = first + h.prefix as usize - 1;
                        let mut retired = h.prefix;
                        let exit = self.pair_exit(
                            h.exit,
                            h.pc + 4 * (h.prefix - 2),
                            self.words[last - 1],
                            budget,
                            ctx,
                            &mut retired,
                        );
                        ctx.provenance.extra_turns = h.turns;
                        return BlockRun::new(
                            finalize_executable_write_exit(self.bank, exit),
                            h.completed + retired,
                        );
                    }
                    HotFinish::Straight { more } => {
                        let next = h.pc + 4 * h.prefix;
                        let exit = if more {
                            BlockExit::Checkpoint(self.key(next))
                        } else {
                            self.transfer(next)
                        };
                        ctx.provenance.extra_turns = h.turns;
                        return BlockRun::new(exit, h.completed + h.prefix);
                    }
                    HotFinish::FinishTurn => {
                        let budget = InstructionBudget::new(h.budget).unwrap();
                        let finish = || {
                            self.finish_turn(
                                self.key(h.pc),
                                budget,
                                ctx,
                                mem,
                                h.prefix,
                                Some(h.exit),
                            )
                        };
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
            }
        }
        self.finish_turn(entry, budget, ctx, mem, 0, None)
    }

    pub fn run(
        &self,
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let range = std::mem::take(&mut ctx.provenance.local_range);
        ctx.provenance.local_call_hosts = None;
        ctx.provenance.local_target_check = None;
        ctx.provenance.local_native_images_disjoint = false;
        self.run_with_range(entry, budget, ctx, mem, range)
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
/// unaligned words and COP1-disabled FP accesses to the semantic kernel for
/// exception precedence.
#[inline]
fn fast_memory_access(
    word: u32,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    retired: u32,
) -> Option<Result<(), crate::DataAccessError>> {
    let op = word >> 26;
    let align_mask = match op {
        32 | 36 | 40 => 0u64,
        33 | 37 | 41 => 1u64,
        35 | 43 => 3u64,
        39 => {
            if ctx.reserves_64_bit_operations() {
                return None;
            }
            3u64
        }
        49 | 57 => {
            if ctx.cop0_status & (1 << 29) == 0 {
                return None;
            }
            3u64
        }
        53 | 61 => {
            if ctx.cop0_status & (1 << 29) == 0 {
                return None;
            }
            7u64
        }
        55 | 63 => {
            if ctx.reserves_64_bit_operations() {
                return None;
            }
            7u64
        }
        _ => return None,
    };
    let address = Rdram::eff_addr(ctx.r((word >> 21 & 31) as u8), word as i16);
    if address & align_mask != 0 {
        return None;
    }
    let rt = (word >> 16 & 31) as u8;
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
        39 => mem
            .try_load_w_translated(ctx, address)
            .map(|x| ctx.set_r(rt, u64::from(x as u32))),
        40 => mem.try_store_b_translated(ctx, address, ctx.r_u32(rt)),
        41 => mem.try_store_h_translated(ctx, address, ctx.r_u32(rt)),
        43 => mem.try_store_w_translated(ctx, address, ctx.r_u32(rt)),
        49 => mem
            .try_load_w_translated(ctx, address)
            .map(|x| ctx.set_f_bits(rt, x as u32)),
        53 => mem
            .try_load_d_translated(ctx, address)
            .map(|x| ctx.set_d_transfer_bits(rt, x)),
        55 => mem
            .try_load_d_translated(ctx, address)
            .map(|x| ctx.set_r(rt, x)),
        57 => mem.try_store_w_translated(ctx, address, ctx.f_bits(rt)),
        61 => mem.try_store_d_translated(ctx, address, ctx.d_transfer_bits(rt)),
        63 => mem.try_store_d_translated(ctx, address, ctx.r(rt)),
        _ => unreachable!(),
    })
}

#[inline]
fn fast_special_hilo(word: u32, ctx: &mut RecompContext) -> bool {
    if word >> 26 != 0 {
        return false;
    }
    match word & 0x3f {
        0x10 => {
            ctx.set_r((word >> 11 & 31) as u8, ctx.hi);
            true
        }
        0x11 => {
            ctx.hi = ctx.r((word >> 21 & 31) as u8);
            true
        }
        0x12 => {
            ctx.set_r((word >> 11 & 31) as u8, ctx.lo);
            true
        }
        0x13 => {
            ctx.lo = ctx.r((word >> 21 & 31) as u8);
            true
        }
        0x18 => {
            let rs = (word >> 21 & 31) as u8;
            let rt = (word >> 16 & 31) as u8;
            ctx.mult_s32(ctx.r(rs), ctx.r(rt));
            true
        }
        0x19 => {
            let rs = (word >> 21 & 31) as u8;
            let rt = (word >> 16 & 31) as u8;
            let p = u64::from(ctx.r_u32(rs)) * u64::from(ctx.r_u32(rt));
            ctx.lo = (p as i32) as i64 as u64;
            ctx.hi = ((p >> 32) as i32) as i64 as u64;
            true
        }
        0x1a => {
            let rs = (word >> 21 & 31) as u8;
            let rt = (word >> 16 & 31) as u8;
            ctx.div_s32(ctx.r(rs), ctx.r(rt));
            true
        }
        0x1b => {
            let rs = (word >> 21 & 31) as u8;
            let rt = (word >> 16 & 31) as u8;
            ctx.div_u32(ctx.r_u32(rs), ctx.r_u32(rt));
            true
        }
        _ => false,
    }
}

enum HotFinish {
    Transfer,
    PairExit,
    Straight { more: bool },
    FinishTurn,
}

#[inline(always)]
fn can_fast_shard(shard: &Shard<'_>, len: u32) -> bool {
    shard.base.wrapping_sub(0x8000_0000) < len
        && shard.words.len() <= (len - (shard.base - 0x8000_0000)) as usize / 4
}

#[inline(always)]
fn lookup_binary<'a>(shards: &[(u32, u32, &'a Shard<'static>)], pc: u32) -> Option<&'a Shard<'static>> {
    shards
        .binary_search_by(|&(start, end, _)| {
            if pc < start {
                std::cmp::Ordering::Greater
            } else if pc >= end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .ok()
        .map(|i| shards[i].2)
}

/// Dispatch one dense C-shard bank with direct cross-shard chaining inside
/// `ctx.provenance.local_range`.
#[allow(clippy::too_many_arguments)]
pub fn run_bank_indexed(
    shards: &[(u32, u32, &Shard<'static>)],
    index: &[u16],
    index_start: u32,
    bank_start: u32,
    bank_end: u32,
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let lookup = |pc: u32| -> Option<&Shard<'static>> {
        if let Some(&id) = index.get((pc.wrapping_sub(index_start) / 4) as usize) {
            if id != 0 {
                return Some(shards[id as usize - 1].2);
            }
        }
        None
    };
    let initial = lookup(entry.pc.get()).or_else(|| lookup_binary(shards, entry.pc.get()));
    let Some(initial_shard) = initial else {
        return BlockRun::new(
            BlockExit::Fault(CpuFault {
                at: entry,
                kind: CpuFaultKind::UnmappedPc {
                    bank_start,
                    bank_end,
                },
            }),
            0,
        );
    };
    run_bank_chain(initial_shard, lookup, entry, budget, ctx, mem)
}

/// Dispatch one sparse C-shard bank with binary-search cross-shard chaining
/// inside `ctx.provenance.local_range`.
pub fn run_bank_binary(
    shards: &[(u32, u32, &Shard<'static>)],
    bank_start: u32,
    bank_end: u32,
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let lookup = |pc: u32| lookup_binary(shards, pc);
    let Some(initial_shard) = lookup(entry.pc.get()) else {
        return BlockRun::new(
            BlockExit::Fault(CpuFault {
                at: entry,
                kind: CpuFaultKind::UnmappedPc {
                    bank_start,
                    bank_end,
                },
            }),
            0,
        );
    };
    run_bank_chain(initial_shard, lookup, entry, budget, ctx, mem)
}

enum BankHotExit<'a> {
    Transfer {
        shard: &'a Shard<'static>,
        pc: u32,
        completed: u32,
        turns: u32,
        prefix: u32,
    },
    PairExit {
        shard: &'a Shard<'static>,
        pc: u32,
        prefix: u32,
        exit: Effect,
        budget: u32,
        completed: u32,
        turns: u32,
    },
    Straight {
        shard: &'a Shard<'static>,
        pc: u32,
        prefix: u32,
        more: bool,
        completed: u32,
        turns: u32,
    },
    FinishTurn {
        shard: &'a Shard<'static>,
        pc: u32,
        prefix: u32,
        exit: Effect,
        budget: u32,
        completed: u32,
        turns: u32,
    },
}

#[inline(always)]
fn read_ram_u32(ram: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes([
        ram[offset],
        ram[offset + 1],
        ram[offset + 2],
        ram[offset + 3],
    ])
}

#[inline(always)]
fn write_ram_u32(ram: &mut [u8], offset: usize, value: u32) {
    let bytes = value.to_ne_bytes();
    ram[offset..offset + 4].copy_from_slice(&bytes);
}

#[inline(always)]
fn ram_words_match(ram: &[u8], offset: usize, words: &[u32]) -> bool {
    for (j, &expected) in words.iter().enumerate() {
        if read_ram_u32(ram, offset + 4 * j) != expected {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineChecked {
    Cold,
    Done,
    Store,
    Boundary,
}

/// Fast inline handler for checked instructions inside `run_bank_chain`'s
/// `with_execution` loop (KSEG0 RDRAM loads/stores including D-cache misses,
/// clean->dirty stores, FP loads/stores, 64-bit loads/stores, and HI/LO ops).
/// Avoids exiting to `finish_turn` and avoids redundant TLS lookups.
/// Fast inline COP1 (FPU) execution inside `continue_turn_in_hot`, reusing the
/// exact `RecompContext` FPU helpers. On any architectural FPU exception or
/// unhandled opcode, restores `(fcsr, diagnostic_prior_fcsr, fpu_cond)` and
/// returns `false` so `finish_turn` raises the exact fault.
#[inline]
fn fast_cop1(word: u32, ctx: &mut RecompContext, hot_cond: &mut u32) -> bool {
    if (*hot_cond & 4) == 0 {
        return false;
    }
    let fmt = (word >> 21 & 31) as u8;
    let ft = (word >> 16 & 31) as u8;
    let fs = (word >> 11 & 31) as u8;
    let fd = (word >> 6 & 31) as u8;
    let func = (word & 63) as u8;
    match fmt {
        0 => {
            ctx.set_r32(ft, ctx.f_bits(fs) as i32);
            true
        }
        1 => {
            ctx.set_r(ft, ctx.d_transfer_bits(fs));
            true
        }
        2 => {
            ctx.set_r32(ft, ctx.read_fcr(fs) as i32);
            true
        }
        4 => {
            ctx.set_f_bits(fs, ctx.r_u32(ft));
            true
        }
        5 => {
            ctx.set_d_transfer_bits(fs, ctx.r(ft));
            true
        }
        16 => match func {
            0..=7 => {
                if func == 6 {
                    ctx.set_d_bits(fd, ctx.fs_d_bits(fs));
                    return true;
                }
                let saved = ctx.save_fpu_trap_state();
                let trapped = match func {
                    0 => ctx.fpu_add_s(fd, fs, ft),
                    1 => ctx.fpu_sub_s(fd, fs, ft),
                    2 => ctx.fpu_mul_s(fd, fs, ft),
                    3 => ctx.fpu_div_s(fd, fs, ft),
                    4 => ctx.fpu_sqrt_s(fd, fs),
                    5 => ctx.fpu_abs_s(fd, fs),
                    7 => ctx.fpu_neg_s(fd, fs),
                    _ => unreachable!(),
                };
                if trapped {
                    ctx.restore_fpu_trap_state(saved);
                    false
                } else {
                    true
                }
            }
            12..=15 | 36 => {
                let mode = if func == 36 { None } else { Some(func - 12) };
                let saved = ctx.save_fpu_trap_state();
                match ctx.try_fpu_to_i32_s(fs, mode) {
                    Ok(v) => {
                        ctx.set_fd_bits(fd, v as u32);
                        true
                    }
                    Err(_) => {
                        ctx.restore_fpu_trap_state(saved);
                        false
                    }
                }
            }
            33 => {
                let saved = ctx.save_fpu_trap_state();
                match ctx.try_cvt_d_s_bits(fs) {
                    Ok(v) => {
                        ctx.set_d_bits(fd, v);
                        true
                    }
                    Err(_) => {
                        ctx.restore_fpu_trap_state(saved);
                        false
                    }
                }
            }
            48..=63 => {
                let saved = ctx.save_fpu_trap_state();
                match ctx.try_fpu_compare_s(fs, ft, func & 0x0f) {
                    Ok(()) => {
                        *hot_cond = (*hot_cond & !1) | u32::from(ctx.fpu_cond);
                        true
                    }
                    Err(_) => {
                        ctx.restore_fpu_trap_state(saved);
                        false
                    }
                }
            }
            _ => false,
        },
        17 => match func {
            0..=7 => {
                if func == 6 {
                    ctx.set_d_bits(fd, ctx.fs_d_bits(fs));
                    return true;
                }
                let saved = ctx.save_fpu_trap_state();
                let trapped = match func {
                    0 => ctx.fpu_add_d(fd, fs, ft),
                    1 => ctx.fpu_sub_d(fd, fs, ft),
                    2 => ctx.fpu_mul_d(fd, fs, ft),
                    3 => ctx.fpu_div_d(fd, fs, ft),
                    4 => ctx.fpu_sqrt_d(fd, fs),
                    5 => ctx.fpu_abs_d(fd, fs),
                    7 => ctx.fpu_neg_d(fd, fs),
                    _ => unreachable!(),
                };
                if trapped {
                    ctx.restore_fpu_trap_state(saved);
                    false
                } else {
                    true
                }
            }
            12..=15 | 36 => {
                let mode = if func == 36 { None } else { Some(func - 12) };
                let saved = ctx.save_fpu_trap_state();
                match ctx.try_fpu_to_i32_d(fs, mode) {
                    Ok(v) => {
                        ctx.set_fd_bits(fd, v as u32);
                        true
                    }
                    Err(_) => {
                        ctx.restore_fpu_trap_state(saved);
                        false
                    }
                }
            }
            32 => {
                let saved = ctx.save_fpu_trap_state();
                match ctx.try_cvt_s_d_bits(fs) {
                    Ok(v) => {
                        ctx.set_fd_bits(fd, v);
                        true
                    }
                    Err(_) => {
                        ctx.restore_fpu_trap_state(saved);
                        false
                    }
                }
            }
            48..=63 => {
                let saved = ctx.save_fpu_trap_state();
                match ctx.try_fpu_compare_d(fs, ft, func & 0x0f) {
                    Ok(()) => {
                        *hot_cond = (*hot_cond & !1) | u32::from(ctx.fpu_cond);
                        true
                    }
                    Err(_) => {
                        ctx.restore_fpu_trap_state(saved);
                        false
                    }
                }
            }
            _ => false,
        },
        20 => match func {
            32 => {
                let saved = ctx.save_fpu_trap_state();
                match ctx.try_cvt_s_w_bits(fs) {
                    Ok(v) => {
                        ctx.set_fd_bits(fd, v);
                        true
                    }
                    Err(_) => {
                        ctx.restore_fpu_trap_state(saved);
                        false
                    }
                }
            }
            33 => {
                let saved = ctx.save_fpu_trap_state();
                match ctx.try_cvt_d_w_bits(fs) {
                    Ok(v) => {
                        ctx.set_d_bits(fd, v);
                        true
                    }
                    Err(_) => {
                        ctx.restore_fpu_trap_state(saved);
                        false
                    }
                }
            }
            _ => false,
        },
        _ => false,
    }
}

#[inline]
fn inline_checked_op(
    e: &crate::runtime::ExecutionState,
    hot: &mut Hot,
    word: u32,
    retired_in_turn: u32,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    cached_kseg0: bool,
) -> InlineChecked {
    let op = word >> 26;
    if op == 0 {
        return if fast_special_hilo(word, ctx) {
            InlineChecked::Done
        } else {
            InlineChecked::Cold
        };
    }
    if op == 16 {
        if word & 0xffe0_ffff == 0x4000_6000 && ctx.cop0_usable() {
            ctx.set_r32((word >> 16 & 31) as u8, ctx.read_cop0(12) as i32);
            return InlineChecked::Done;
        }
        return InlineChecked::Cold;
    }
    if op == 17 {
        return if fast_cop1(word, ctx, &mut hot.cond) {
            InlineChecked::Done
        } else {
            InlineChecked::Cold
        };
    }
    let (width, is_store, needs_cop1) = match op {
        32 | 36 => (1u32, false, false),
        33 | 37 => (2u32, false, false),
        35 | 39 => (4u32, false, false),
        49 => (4u32, false, true),
        53 => (8u32, false, true),
        55 => (8u32, false, false),
        40 => (1u32, true, false),
        41 => (2u32, true, false),
        43 => (4u32, true, false),
        57 => (4u32, true, true),
        61 => (8u32, true, true),
        63 => (8u32, true, false),
        _ => return InlineChecked::Cold,
    };
    if needs_cop1 && (hot.cond & 4) == 0 {
        return InlineChecked::Cold;
    }
    if is_store && hot.stores == 0 {
        return InlineChecked::Cold;
    }
    debug_assert!(!ctx.reserves_64_bit_operations());
    let va = Rdram::eff_addr(ctx.r((word >> 21 & 31) as u8), word as i16);
    let offset = va.wrapping_sub(0xffff_ffff_8000_0000);
    let len = u64::from(hot.len);
    if offset >= len || (offset & u64::from(width - 1)) != 0 || offset + u64::from(width) > len {
        return InlineChecked::Cold;
    }
    let p = offset as u32;
    let p_idx = p as usize;
    let rt = (word >> 16 & 31) as u8;

    if !is_store {
        if cached_kseg0 {
            let stalls = crate::primary_cache::access_with_stalls(
                &e.clock.dcache,
                va,
                p,
                crate::DataAccessKind::Load,
            );
            if stalls != 0 {
                e.charge_stall_cycles(stalls);
            }
        }
        let ram = mem.c_turn_storage();
        match op {
            32 => ctx.set_r(rt, (ram[p_idx ^ 3] as i8) as i64 as u64),
            36 => ctx.set_r(rt, u64::from(ram[p_idx ^ 3])),
            33 => {
                let off = p_idx ^ 2;
                let half = u16::from_ne_bytes([ram[off], ram[off + 1]]);
                ctx.set_r(rt, (half as i16) as i64 as u64);
            }
            37 => {
                let off = p_idx ^ 2;
                let half = u16::from_ne_bytes([ram[off], ram[off + 1]]);
                ctx.set_r(rt, u64::from(half));
            }
            35 => ctx.set_r32(rt, read_ram_u32(ram, p_idx) as i32),
            39 => ctx.set_r(rt, u64::from(read_ram_u32(ram, p_idx))),
            49 => ctx.set_f_bits(rt, read_ram_u32(ram, p_idx)),
            53 => {
                let hi = u64::from(read_ram_u32(ram, p_idx));
                let lo = u64::from(read_ram_u32(ram, p_idx + 4));
                ctx.set_d_transfer_bits(rt, (hi << 32) | lo);
            }
            55 => {
                let hi = u64::from(read_ram_u32(ram, p_idx));
                let lo = u64::from(read_ram_u32(ram, p_idx + 4));
                ctx.set_r(rt, (hi << 32) | lo);
            }
            _ => unreachable!(),
        }
        return InlineChecked::Done;
    }

    if p < hot.pre_store_hi && p + width > hot.pre_store_lo {
        let page = (p >> 12) as usize;
        if (e.pre_store_pages[page >> 6].get() >> (page & 63)) & 1 != 0 {
            return InlineChecked::Cold;
        }
    }
    if cached_kseg0 {
        let stalls = crate::primary_cache::access_with_stalls(
            &e.clock.dcache,
            va,
            p,
            crate::DataAccessKind::Store,
        );
        if stalls != 0 {
            e.charge_stall_cycles(stalls);
        }
    }
    let ram = mem.c_turn_storage();
    let low_word = match op {
        40 => {
            let v = ctx.r_u32(rt);
            ram[p_idx ^ 3] = v as u8;
            v
        }
        41 => {
            let v = ctx.r_u32(rt);
            let off = p_idx ^ 2;
            let bytes = (v as u16).to_ne_bytes();
            ram[off..off + 2].copy_from_slice(&bytes);
            v
        }
        43 => {
            let v = ctx.r_u32(rt);
            write_ram_u32(ram, p_idx, v);
            v
        }
        57 => {
            let v = ctx.f_bits(rt);
            write_ram_u32(ram, p_idx, v);
            v
        }
        61 => {
            let v = ctx.d_transfer_bits(rt);
            write_ram_u32(ram, p_idx, (v >> 32) as u32);
            write_ram_u32(ram, p_idx + 4, v as u32);
            v as u32
        }
        63 => {
            let v = ctx.r(rt);
            write_ram_u32(ram, p_idx, (v >> 32) as u32);
            write_ram_u32(ram, p_idx + 4, v as u32);
            v as u32
        }
        _ => unreachable!(),
    };

    if !hot.epoch.is_null() {
        e.mark_single_page(p);
        InlineChecked::Store
    } else {
        if hot.stalls != 0 {
            e.charge_cpu_stall_cycles(hot.stalls);
            hot.stalls = 0;
        }
        let before = e.stall_cycles.get();
        e.set_retired_in_turn(hot.completed + retired_in_turn);
        crate::runtime::publish_c_store_in(e, p, width, low_word);
        let boundary = e.post_instruction_boundaries_pending()
            || e.reads_are_observed()
            || !crate::runtime::c_store_allowed();
        let native_stop = !e.local_native_images_disjoint.get() && e.native_lookup_pending();
        let stop_chain = boundary || native_stop || e.stall_cycles.get() != before;
        if stop_chain {
            hot.hi = 0;
        }
        if boundary {
            InlineChecked::Boundary
        } else {
            InlineChecked::Store
        }
    }
}

/// Continue the current turn after `run_hot` bailed on a checked instruction
/// (most commonly a D-cache miss, clean->dirty store, FP load/store, or HI/LO op),
/// finishing the turn inside the active `with_execution` borrow so execution can
/// chain straight back into `run_hot` on the next shard.
#[inline]
fn continue_turn_in_hot(
    e: &crate::runtime::ExecutionState,
    hot: &mut Hot,
    shard: &Shard<'static>,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    cached_kseg0: bool,
) {
    let first = ((hot.pc - shard.base) / 4) as usize;
    let code_base = (shard.base - 0x8000_0000) as usize;
    let (end, is_fixed) = match shard.entries {
        Entries::Resident(n) => {
            if first >= n {
                return;
            }
            (n, false)
        }
        Entries::Fixed(table) => {
            let flags = table.get(first).copied().unwrap_or(0);
            let len = usize::from(flags & 255);
            if len == 0 || (flags & NEEDS_COP1 != 0 && (hot.cond & 4) == 0) {
                return;
            }
            if hot.prefix == 0 {
                let check_len = len + usize::from(flags & CHECK_NEXT != 0);
                if !ram_words_match(
                    mem.c_turn_storage(),
                    code_base + 4 * first,
                    &shard.words[first..first + check_len],
                ) {
                    return;
                }
            }
            (first + len, true)
        }
    };
    let mut i = first + hot.prefix as usize;
    while i < end && (i - first) < hot.budget as usize {
        let word = shard.words[i];
        if !is_fixed && read_ram_u32(mem.c_turn_storage(), code_base + 4 * i) != word {
            return;
        }
        let writes = shard.costs[i].writes as usize;
        if writes != 0 {
            let count = writes
                .min(hot.budget as usize - (i - first))
                .min(end - i);
            if !is_fixed
                && count > 1
                && !ram_words_match(
                    mem.c_turn_storage(),
                    code_base + 4 * (i + 1),
                    &shard.words[i + 1..i + count],
                )
            {
                return;
            }
            (shard.operation)(i as u32, ctx.writable_gprs(), hot.cond & 3, count as u32);
            i += count;
            hot.prefix = (i - first) as u32;
            continue;
        }
        if shard.costs[i].checked != 0 {
            match inline_checked_op(e, hot, word, (i - first) as u32, ctx, mem, cached_kseg0) {
                InlineChecked::Cold => return,
                InlineChecked::Done => {
                    i += 1;
                    hot.prefix = (i - first) as u32;
                    continue;
                }
                InlineChecked::Store => {
                    i += 1;
                    hot.prefix = (i - first) as u32;
                    if is_fixed
                        && !ram_words_match(
                            mem.c_turn_storage(),
                            code_base + 4 * i,
                            &shard.words[i..end],
                        )
                    {
                        hot.exit.kind = Kind::Checked as u32;
                        return;
                    }
                    continue;
                }
                InlineChecked::Boundary => {
                    i += 1;
                    hot.prefix = (i - first) as u32;
                    if is_fixed
                        && !ram_words_match(
                            mem.c_turn_storage(),
                            code_base + 4 * i,
                            &shard.words[i..end],
                        )
                    {
                        hot.exit.kind = Kind::Checked as u32;
                    }
                    return;
                }
            }
        }
        if i + 1 >= shard.words.len()
            || (hot.budget as usize) - (i - first) < 2
            || shard.costs[i + 1].prohibited != 0
            || (word >> 26) == 16
            || ((word >> 26) == 17 && (hot.cond & 4) == 0)
        {
            return;
        }
        let edge = (shard.operation)(i as u32, ctx.writable_gprs(), hot.cond & 3, 1);
        if edge.kind < Kind::Transfer as u32 {
            return;
        }
        if edge.kind != Kind::Annul as u32
            && !is_fixed
            && read_ram_u32(mem.c_turn_storage(), code_base + 4 * (i + 1)) != shard.words[i + 1]
        {
            return;
        }
        let dest = edge.dest as u8;
        let old = if dest != 0 { ctx.r(dest) } else { 0 };
        if dest != 0 {
            ctx.set_r32(dest, (shard.base + 4 * i as u32 + 8) as i32);
        }
        if edge.kind != Kind::Annul as u32 {
            if shard.costs[i + 1].writes != 0 {
                (shard.operation)((i + 1) as u32, ctx.writable_gprs(), hot.cond & 3, 1);
            } else if shard.costs[i + 1].checked != 0 {
                if inline_checked_op(
                    e,
                    hot,
                    shard.words[i + 1],
                    (i - first) as u32,
                    ctx,
                    mem,
                    cached_kseg0,
                ) == InlineChecked::Cold
                {
                    if dest != 0 {
                        ctx.set_r(dest, old);
                    }
                    return;
                }
            } else {
                if dest != 0 {
                    ctx.set_r(dest, old);
                }
                return;
            }
        }
        hot.prefix = (i + 2 - first) as u32;
        hot.exit = edge;
        return;
    }
}

#[inline(always)]
fn shard_entry_end(shard: &Shard<'_>) -> u32 {
    let n = match shard.entries {
        Entries::Resident(n) => n as u32,
        Entries::Fixed(table) => table.len() as u32,
    };
    shard.base.wrapping_add(4 * n)
}

#[inline(always)]
fn configure_hot_bounds(
    hot: &mut Hot,
    shard: &Shard<'_>,
    range: &Range<u32>,
    chain_ok: bool,
    has_dynamic_blocks: bool,
    target_check: Option<crate::LocalTargetCheck>,
    local_call_hosts: Option<&crate::run_evidence::LocalCallHosts>,
) {
    if !chain_ok {
        hot.lo = 0;
        hot.hi = 0;
        return;
    }
    let needs_span_check = target_check.is_some_and(|c| !c.calls_only);
    if needs_span_check || has_dynamic_blocks {
        let lo = shard.base.max(range.start);
        let hi = shard_entry_end(shard).min(range.end);
        let span_ok = lo < hi
            && (!needs_span_check || target_check.is_none_or(|c| (c.span_clean)(lo, hi)))
            && local_call_hosts.is_none_or(|h| !h.overlaps_dynamic(lo, hi));
        if span_ok {
            hot.lo = lo;
            hot.hi = hi;
        } else {
            hot.lo = 0;
            hot.hi = 0;
        }
    } else {
        hot.lo = range.start;
        hot.hi = range.end;
    }
}

fn run_bank_chain<'a>(
    initial_shard: &'a Shard<'static>,
    lookup: impl Fn(u32) -> Option<&'a Shard<'static>>,
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let range = std::mem::take(&mut ctx.provenance.local_range);
    let local_call_hosts = std::mem::take(&mut ctx.provenance.local_call_hosts);
    let target_check = std::mem::take(&mut ctx.provenance.local_target_check);
    let native_disjoint = std::mem::take(&mut ctx.provenance.local_native_images_disjoint);
    ctx.provenance.c_runner = true;
    ctx.provenance.turn_used_c_runner = true;
    if range.start >= range.end
        || entry.bank != initial_shard.bank
        || entry.pc.get() & 3 != 0
        || cfg!(feature = "diagnostic-targeted-checkpoint")
    {
        return initial_shard.run_with_range(entry, budget, ctx, mem, range);
    }
    let len = mem.as_slice().len().min(crate::runtime::RDRAM_LEN) as u32 & !3;
    let tlb_tag_before = ctx.translation_state_tag();
    let mut stall_at_entry: Option<u32> = None;
    let mut total_completed = 0u32;
    let mut total_turns = 0u32;
    let mut current_pc = entry.pc.get();
    let mut current_shard = initial_shard;
    let observing = crate::run_evidence::is_observing();

    loop {
        let remaining = if total_turns == 0 {
            budget.get()
        } else {
            let stalled_so_far = crate::mmio_stall_cycles()
                .saturating_sub(stall_at_entry.unwrap_or(0));
            budget
                .get()
                .saturating_sub(total_completed.saturating_add(stalled_so_far))
        };
        if total_turns > 0 && remaining < InstructionBudget::MIN {
            ctx.provenance.extra_turns = total_turns - 1;
            return BlockRun::new(current_shard.transfer(current_pc), total_completed);
        }
        let step_budget = InstructionBudget::new(remaining).unwrap();
        let fast = ctx.in_kernel_mode() && can_fast_shard(current_shard, len);
        let hot_outcome = if fast {
            let cached_kseg0 = ctx.kseg0_cached();
            let mut run_hot_loop = || {
                crate::runtime::with_execution(|e| {
                    if stall_at_entry.is_none() {
                        stall_at_entry = Some(e.stall_cycles.get());
                    }
                    if e.reads_are_observed() || e.post_instruction_boundaries_pending() {
                        return None;
                    }
                    let tags = e.clock.c_turn_tags()?;
                    let (epoch, pages) = e
                        .unobserved_epochs()
                        .unwrap_or((std::ptr::null_mut(), std::ptr::null()));
                    struct DisjointGuard<'g>(&'g std::cell::Cell<bool>, bool);
                    impl Drop for DisjointGuard<'_> {
                        fn drop(&mut self) {
                            self.0.set(self.1);
                        }
                    }
                    let _disjoint_guard = DisjointGuard(
                        &e.local_native_images_disjoint,
                        e.local_native_images_disjoint.replace(native_disjoint),
                    );
                    let mut chain_ok =
                        (native_disjoint || !e.native_lookup_pending()) && ctx.count_is_settled();
                    let mut hot = Hot {
                        regs: std::ptr::null_mut(),
                        ram: std::ptr::null_mut(),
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
                        lo: 0,
                        hi: 0,
                        pre_store_lo: e.pre_store_lo.get(),
                        pre_store_hi: e.pre_store_hi.get(),
                        cond: u32::from(ctx.fpu_cond)
                            | (u32::from(ctx.cop0_cond) << 1)
                            | (u32::from(ctx.cop0_status & (1 << 29) != 0) << 2),
                        stores: u32::from(crate::runtime::c_store_allowed()),
                        pc: current_pc,
                        budget: step_budget.get(),
                        completed: 0,
                        turns: 0,
                        stalls: 0,
                        prefix: 0,
                    };
                    let stall_before_hot = e.stall_cycles.get();
                    let has_dynamic_blocks = local_call_hosts
                        .as_ref()
                        .is_some_and(|h| h.overlaps_dynamic(range.start, range.end));
                    let mut shard = current_shard;
                    loop {
                        configure_hot_bounds(
                            &mut hot,
                            shard,
                            &range,
                            chain_ok,
                            has_dynamic_blocks,
                            target_check,
                            local_call_hosts.as_ref(),
                        );
                        let had_hi = hot.hi != 0;
                        // Re-derive raw pointers immediately before entering C so
                        // intermediate `&mut ctx` / `&mut mem` borrows never alias
                        // or invalidate them.
                        hot.regs = ctx.writable_gprs().as_mut_ptr();
                        hot.ram = mem.c_turn_storage().as_mut_ptr();
                        hot.exit.kind = Kind::Write as u32;
                        (shard.hot)(&mut hot);
                        if had_hi && hot.hi == 0 {
                            chain_ok = false;
                        }
                        if hot.turns != 0 && hot.prefix == 0 {
                            let hot_stalls = hot
                                .stalls
                                .saturating_add(e.stall_cycles.get().saturating_sub(stall_before_hot));
                            let rem_now = step_budget
                                .get()
                                .saturating_sub(hot.completed.saturating_add(hot_stalls));
                            if rem_now >= InstructionBudget::MIN
                                && chain_ok
                                && hot.pc >= range.start
                                && hot.pc < range.end
                                && !e.post_instruction_boundaries_pending()
                                && (native_disjoint || !e.native_lookup_pending())
                                && !e.reads_are_observed()
                                && local_call_hosts
                                    .as_ref()
                                    .is_none_or(|h| !h.contains_dynamic(hot.pc))
                                && target_check
                                    .is_none_or(|c| c.calls_only || (c.line_clean)(hot.pc))
                            {
                                if let Some(next_shard) = lookup(hot.pc) {
                                    if !std::ptr::eq(next_shard, shard) {
                                        if can_fast_shard(next_shard, len) {
                                            hot.budget = rem_now;
                                            shard = next_shard;
                                            continue;
                                        }
                                    } else {
                                        // Turn 2 inside the same shard stopped at prefix 0
                                        // (typically a D-cache miss or FP load/store); try
                                        // finishing the turn inline before falling back.
                                        hot.budget = rem_now;
                                        hot.exit.kind = Kind::Write as u32;
                                        let had_hi2 = hot.hi != 0;
                                        continue_turn_in_hot(e, &mut hot, shard, ctx, mem, cached_kseg0);
                                        if had_hi2 && hot.hi == 0 {
                                            chain_ok = false;
                                        }
                                        if hot.prefix == 0 && hot.exit.kind == Kind::Write as u32 {
                                            if hot.stalls != 0 {
                                                e.charge_cpu_stall_cycles(hot.stalls);
                                            }
                                            return Some(BankHotExit::FinishTurn {
                                                shard,
                                                pc: hot.pc,
                                                prefix: 0,
                                                exit: hot.exit,
                                                budget: rem_now,
                                                completed: hot.completed,
                                                turns: hot.turns,
                                            });
                                        }
                                    }
                                }
                            }
                            if hot.prefix == 0 && hot.exit.kind == Kind::Write as u32 {
                                if hot.stalls != 0 {
                                    e.charge_cpu_stall_cycles(hot.stalls);
                                }
                                return Some(BankHotExit::Transfer {
                                    shard,
                                    pc: hot.pc,
                                    completed: hot.completed,
                                    turns: hot.turns,
                                    prefix: 0,
                                });
                            }
                        } else if hot.exit.kind == Kind::Write as u32
                            && !e.post_instruction_boundaries_pending()
                        {
                            let had_hi2 = hot.hi != 0;
                            continue_turn_in_hot(e, &mut hot, shard, ctx, mem, cached_kseg0);
                            if had_hi2 && hot.hi == 0 {
                                chain_ok = false;
                            }
                        }
                        if hot.exit.kind >= Kind::Transfer as u32 {
                            let first = ((hot.pc - shard.base) / 4) as usize;
                            let last = first + hot.prefix as usize - 1;
                            let static_stall = shard.costs[last].through
                                - shard.costs[first].through
                                + u32::from(shard.costs[first].own);
                            let fetch_stall =
                                e.clock.fetch_at_exit(hot.pc, hot.pc & 0x1FFF_FFFF, hot.prefix);
                            let turn_stalls = static_stall + fetch_stall;
                            let kind = hot.exit.kind();
                            let next_pc = hot.exit.value as u32;
                            let is_call_edge = matches!(kind, Kind::Call | Kind::JumpLink);
                            let chainable_edge = chain_ok
                                && next_pc >= range.start
                                && next_pc < range.end
                                && !e.post_instruction_boundaries_pending()
                                && (native_disjoint || !e.native_lookup_pending())
                                && !e.reads_are_observed()
                                && match kind {
                                    Kind::Transfer | Kind::Annul | Kind::Fallthrough => {
                                        local_call_hosts
                                            .as_ref()
                                            .is_none_or(|h| !h.contains_dynamic(next_pc))
                                    }
                                    Kind::Call => local_call_hosts
                                        .as_ref()
                                        .is_some_and(|hosts| !hosts.contains_call_host(next_pc)),
                                    Kind::Jump => {
                                        !observing
                                            && WidePc::new(hot.exit.value).is_none()
                                            && next_pc & 3 == 0
                                            && !ctx.is_thread_return(next_pc)
                                            && local_call_hosts
                                                .as_ref()
                                                .is_none_or(|h| !h.contains_dynamic(next_pc))
                                    }
                                    Kind::JumpLink => {
                                        !observing
                                            && WidePc::new(hot.exit.value).is_none()
                                            && next_pc & 3 == 0
                                            && local_call_hosts
                                                .as_ref()
                                                .is_some_and(|hosts| !hosts.contains_call_host(next_pc))
                                    }
                                    Kind::Yield | Kind::Write | Kind::Checked => false,
                                }
                                && target_check.is_none_or(|c| {
                                    (!is_call_edge && c.calls_only) || (c.line_clean)(next_pc)
                                });
                            if chainable_edge {
                                if let Some(next_shard) = lookup(next_pc) {
                                    if can_fast_shard(next_shard, len) {
                                        if matches!(kind, Kind::Jump | Kind::JumpLink) {
                                            let branch_pc = hot.pc + 4 * (hot.prefix - 2);
                                            let word = shard.words[last - 1];
                                            ctx.record_indirect_transfer(
                                                shard.bank.get(),
                                                branch_pc,
                                                (word >> 21 & 31) as u8,
                                                next_pc,
                                                (kind == Kind::JumpLink).then_some(branch_pc + 8),
                                            );
                                        }
                                        hot.stalls += turn_stalls;
                                        hot.completed += hot.prefix;
                                        hot.turns += 1;
                                        hot.pc = next_pc;
                                        hot.prefix = 0;
                                        let total_stalls = hot.stalls.saturating_add(
                                            e.stall_cycles.get().saturating_sub(stall_before_hot),
                                        );
                                        let rem_now = step_budget.get().saturating_sub(
                                            hot.completed.saturating_add(total_stalls),
                                        );
                                        if rem_now < InstructionBudget::MIN {
                                            if hot.stalls != 0 {
                                                e.charge_cpu_stall_cycles(hot.stalls);
                                            }
                                            return Some(BankHotExit::Transfer {
                                                shard,
                                                pc: hot.pc,
                                                completed: hot.completed,
                                                turns: hot.turns,
                                                prefix: 0,
                                            });
                                        }
                                        hot.budget = rem_now;
                                        shard = next_shard;
                                        continue;
                                    }
                                }
                            }
                            let owed = hot.stalls + turn_stalls;
                            if owed != 0 {
                                e.charge_cpu_stall_cycles(owed);
                            }
                            return Some(BankHotExit::PairExit {
                                shard,
                                pc: hot.pc,
                                prefix: hot.prefix,
                                exit: hot.exit,
                                budget: hot.budget,
                                completed: hot.completed,
                                turns: hot.turns,
                            });
                        }
                        if hot.prefix != 0
                            && hot.exit.kind == Kind::Write as u32
                            && !e.post_instruction_boundaries_pending()
                        {
                            let first = ((hot.pc - shard.base) / 4) as usize;
                            let more = match shard.entries {
                                Entries::Resident(n) => first + (hot.prefix as usize) < n,
                                Entries::Fixed(table) => hot.prefix < u32::from(table[first] & 255),
                            };
                            if !more || hot.prefix == hot.budget {
                                let last = first + hot.prefix as usize - 1;
                                let static_stall = shard.costs[last].through
                                    - shard.costs[first].through
                                    + u32::from(shard.costs[first].own);
                                let fetch_stall =
                                    e.clock.fetch_at_exit(hot.pc, hot.pc & 0x1FFF_FFFF, hot.prefix);
                                let turn_stalls = static_stall + fetch_stall;
                                let next_pc = hot.pc + 4 * hot.prefix;
                                if !more
                                    && chain_ok
                                    && next_pc >= range.start
                                    && next_pc < range.end
                                    && (native_disjoint || !e.native_lookup_pending())
                                    && !e.reads_are_observed()
                                    && local_call_hosts
                                        .as_ref()
                                        .is_none_or(|h| !h.contains_dynamic(next_pc))
                                    && target_check
                                        .is_none_or(|c| c.calls_only || (c.line_clean)(next_pc))
                                {
                                    if let Some(next_shard) = lookup(next_pc) {
                                        if can_fast_shard(next_shard, len) {
                                            hot.stalls += turn_stalls;
                                            hot.completed += hot.prefix;
                                            hot.turns += 1;
                                            hot.pc = next_pc;
                                            hot.prefix = 0;
                                            let total_stalls = hot.stalls.saturating_add(
                                                e.stall_cycles
                                                    .get()
                                                    .saturating_sub(stall_before_hot),
                                            );
                                            let rem_now = step_budget.get().saturating_sub(
                                                hot.completed.saturating_add(total_stalls),
                                            );
                                            if rem_now < InstructionBudget::MIN {
                                                if hot.stalls != 0 {
                                                    e.charge_cpu_stall_cycles(hot.stalls);
                                                }
                                                return Some(BankHotExit::Transfer {
                                                    shard,
                                                    pc: hot.pc,
                                                    completed: hot.completed,
                                                    turns: hot.turns,
                                                    prefix: 0,
                                                });
                                            }
                                            hot.budget = rem_now;
                                            shard = next_shard;
                                            continue;
                                        }
                                    }
                                }
                                let owed = hot.stalls + turn_stalls;
                                if owed != 0 {
                                    e.charge_cpu_stall_cycles(owed);
                                }
                                return Some(BankHotExit::Straight {
                                    shard,
                                    pc: hot.pc,
                                    prefix: hot.prefix,
                                    more,
                                    completed: hot.completed,
                                    turns: hot.turns,
                                });
                            }
                        }
                        if hot.stalls != 0 {
                            e.charge_cpu_stall_cycles(hot.stalls);
                        }
                        return Some(BankHotExit::FinishTurn {
                            shard,
                            pc: hot.pc,
                            prefix: hot.prefix,
                            exit: hot.exit,
                            budget: hot.budget,
                            completed: hot.completed,
                            turns: hot.turns,
                        });
                    }
                })
            };
            if total_completed == 0 {
                run_hot_loop()
            } else {
                crate::with_mmio_turn(total_completed, run_hot_loop)
            }
        } else {
            None
        };

        let (finish_shard, finish_pc, finish_budget, finish_prefix, finish_exit, hot_completed, hot_turns) =
            match hot_outcome {
                Some(BankHotExit::Transfer {
                    shard,
                    pc,
                    completed,
                    turns,
                    prefix,
                }) => {
                    ctx.advance_cop0_random(completed + prefix);
                    total_completed += completed;
                    total_turns += turns;
                    ctx.provenance.extra_turns = total_turns - 1;
                    return BlockRun::new(shard.transfer(pc), total_completed);
                }
                Some(BankHotExit::PairExit {
                    shard,
                    pc,
                    prefix,
                    exit,
                    budget: turn_budget_raw,
                    completed,
                    turns,
                }) => {
                    ctx.advance_cop0_random(completed + prefix);
                    let turn_budget = InstructionBudget::new(turn_budget_raw).unwrap();
                    let first = ((pc - shard.base) / 4) as usize;
                    let last = first + prefix as usize - 1;
                    let mut retired = prefix;
                    let block_exit = shard.pair_exit(
                        exit,
                        pc + 4 * (prefix - 2),
                        shard.words[last - 1],
                        turn_budget,
                        ctx,
                        &mut retired,
                    );
                    total_completed += completed + retired;
                    total_turns += turns + 1;
                    ctx.provenance.extra_turns = total_turns - 1;
                    return BlockRun::new(
                        finalize_executable_write_exit(shard.bank, block_exit),
                        total_completed,
                    );
                }
                Some(BankHotExit::Straight {
                    shard,
                    pc,
                    prefix,
                    more,
                    completed,
                    turns,
                }) => {
                    ctx.advance_cop0_random(completed + prefix);
                    let next = pc + 4 * prefix;
                    let exit = if more {
                        BlockExit::Checkpoint(shard.key(next))
                    } else {
                        shard.transfer(next)
                    };
                    total_completed += completed + prefix;
                    total_turns += turns + 1;
                    ctx.provenance.extra_turns = total_turns - 1;
                    return BlockRun::new(exit, total_completed);
                }
                Some(BankHotExit::FinishTurn {
                    shard,
                    pc,
                    prefix,
                    exit,
                    budget: turn_budget_raw,
                    completed,
                    turns,
                }) => {
                    ctx.advance_cop0_random(completed + prefix);
                    (
                        shard,
                        pc,
                        InstructionBudget::new(turn_budget_raw).unwrap(),
                        prefix,
                        Some(exit),
                        completed,
                        turns,
                    )
                }
                None => (current_shard, current_pc, step_budget, 0, None, 0, 0),
            };

        let prior_completed = total_completed + hot_completed;
        if stall_at_entry.is_none() {
            stall_at_entry = Some(crate::mmio_stall_cycles());
        }
        let finish = || {
            finish_shard.finish_turn(
                finish_shard.key(finish_pc),
                finish_budget,
                ctx,
                mem,
                finish_prefix,
                finish_exit,
            )
        };
        let turn_run = if prior_completed == 0 {
            finish()
        } else {
            crate::with_mmio_turn(prior_completed, finish)
        };
        total_completed = prior_completed + turn_run.instructions;
        total_turns += hot_turns + 1;

        let next_local_edge = match turn_run.exit {
            BlockExit::Transfer(next)
                if next.bank == entry.bank
                    && local_call_hosts
                        .as_ref()
                        .is_none_or(|h| !h.contains_dynamic(next.pc.get())) =>
            {
                Some((next.pc.get(), false))
            }
            BlockExit::ResolveCall {
                source_bank,
                target_pc,
                ..
            } if source_bank == entry.bank
                && local_call_hosts
                    .as_ref()
                    .is_some_and(|hosts| !hosts.contains_call_host(target_pc.get())) =>
            {
                Some((target_pc.get(), true))
            }
            _ => None,
        };
        if let Some((next_pc, is_call_edge)) = next_local_edge {
            if turn_run.instructions > 0
                && !observing
                && range.contains(&next_pc)
                && ctx.translation_state_tag() == tlb_tag_before
                && ctx.count_is_settled()
                && target_check
                    .is_none_or(|c| (!is_call_edge && c.calls_only) || (c.line_clean)(next_pc))
                && !crate::runtime::with_execution(|e| {
                    e.post_instruction_boundaries_pending()
                        || (!native_disjoint && e.native_lookup_pending())
                        || e.reads_are_observed()
                })
            {
                if let Some(next_shard) = lookup(next_pc) {
                    current_pc = next_pc;
                    current_shard = next_shard;
                    continue;
                }
            }
        }
        ctx.provenance.extra_turns = total_turns - 1;
        return BlockRun::new(turn_run.exit, total_completed);
    }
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
        if fast_special_hilo(word, ctx) {
            ctx.advance_cop0_random(1);
            return Ok(1);
        }
        if let Some(access) = fast_memory_access(word, ctx, mem, retired) {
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
