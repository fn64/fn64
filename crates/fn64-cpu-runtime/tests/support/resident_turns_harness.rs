// Compiled by `tests/native_turns.rs` behind `native_turns_harness.rs`, and by the
// turn check of the field probe.
//
// A resident turn is not one dynamic block: it runs on through the 64
// instruction limit, a page end and most block ends, and stops at a transfer, a
// changed word, the end of its shard or its budget. So each turn starts from one
// machine state in both lanes, with one budget. The dynamic lane joins blocks
// only where the code runs straight on, and has to find the end itself. It is
// told how far to go only where native code alone ends a turn: at a changed word
// and at the end of a shard, which the harness checks first.

/// What differed in one turn. Time is kept apart from everything else.
#[derive(Default)]
struct TurnDifference {
    machine: std::collections::BTreeSet<String>,
    time: std::collections::BTreeSet<String>,
    known: Option<Known>,
}

/// One machine, copied for the second lane.
#[derive(Clone)]
struct Machine {
    ctx: RecompContext,
    storage: Vec<u8>,
    icache: Vec<u32>,
    dcache: Vec<u32>,
    count_phase: u8,
    /// Stalls that the machine still owes from earlier turns.
    open: u32,
    /// What the devices answer. `None` is the made-up device.
    log: Option<Log>,
}

/// What one lane left behind. Nothing is applied to it or taken away before it
/// is compared.
struct Left {
    /// In front of the exception that the turn raised, if any. Entering it would
    /// overwrite what a lane did to EPC, Cause and BadVAddr.
    machine: Machine,
    retired: u32,
    stall: u32,
    /// Transfers charged at the access, including data-cache refills.
    bus_stall: u32,
    blocks: u32,
    /// What the first dynamic block retired, if others follow it.
    first_block: Option<u32>,
    /// Or what the lane panicked with, which is where its machine stands.
    raw: Result<BlockExit, String>,
    exit: String,
    next: Option<u32>,
    devices: Vec<(char, u64, u32)>,
    /// The same with their cost, for another lane.
    accesses: Vec<Access>,
    /// Every store into memory: channel, offset and length. A store that is undone
    /// leaves the bytes as they were.
    writes: Vec<GuestWriteEvent>,
    /// How far the epoch of guest writes moved.
    epoch: u64,
    /// Whether Count is half a step ahead. The snapshot leaves that out.
    half_count: bool,
    /// Whether it asked for an interrupt window. A checkpoint serves the request,
    /// and does not tell where the budget ends too.
    window: Option<bool>,
    /// Requests left open that nothing here serves: an executable write, another
    /// lookup of native images, and an interrupt window behind a checkpoint.
    requests: [bool; 3],
}

impl Left {
    fn fault(&self) -> Option<CpuFault> {
        match self.raw {
            Ok(BlockExit::Fault(fault)) => Some(fault),
            _ => None,
        }
    }

    /// The same state with an exception, which is not entered.
    fn raising(self, fault: CpuFault, retired: u32) -> Self {
        let raw = BlockExit::Fault(fault);
        Self {
            exit: left_through(&raw),
            next: None,
            raw: Ok(raw),
            retired,
            ..self
        }
    }

    fn brief(&self) -> String {
        format!(
            "retired {} stall {} blocks {} window {:?} {}",
            self.retired, self.stall, self.blocks, self.window, self.exit
        )
    }
}

thread_local! {
    static DEVICES: std::cell::RefCell<Vec<(char, u64, u32)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static WRITES: std::cell::RefCell<Vec<GuestWriteEvent>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

use fn64_cpu_runtime::{execution::UnbackedFetchRegion, CodeCatalog, GuestWriteEvent};

const ERET: u32 = 0x4200_0018;

/// Every read has a side effect: the next one returns something else.
/// One access of a live turn to a device, for the other lane.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Access {
    write: bool,
    address: u64,
    /// `None` if there is no device.
    value: Option<u32>,
    /// What the access cost.
    stall: u32,
}

/// What a live turn learned from outside, for the other lane.
#[derive(Clone, Debug, Default)]
struct Log {
    accesses: Vec<Access>,
    levels: Vec<Level>,
}

/// What a lane saw when it asked for the interrupt line or for a held switch.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Level {
    held: bool,
    /// The device accesses in front of the question.
    accesses: usize,
    up: bool,
}

thread_local! {
    static LEVELS: std::cell::RefCell<Vec<Level>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static ACCESSES: std::cell::RefCell<Vec<Access>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// What the made-up device charges.
    static DEVICE_COST: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The accesses to replay, instead of the made-up device.
    static REPLAY: std::cell::RefCell<Option<std::collections::VecDeque<Access>>> =
        const { std::cell::RefCell::new(None) };
    /// What the accesses of this lane cost so far.
    static BUS_STALL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The next access of the log. Any other access gets no device, and is missing in
/// the comparison of `DEVICES`.
fn replayed(write: bool, address: u64, value: Option<u32>) -> Option<Access> {
    REPLAY.with_borrow_mut(|log| {
        let log = log.as_mut()?;
        let access = log.pop_front().filter(|access| {
            (access.write, access.address) == (write, address)
                && (!write || access.value.is_none() || access.value == value)
        });
        let Some(access) = access else {
            log.clear();
            DEVICES.with_borrow_mut(|seen| seen.push(('?', address, value.unwrap_or(0))));
            let value = None;
            return Some(Access {
                write,
                address,
                value,
                stall: 0,
            });
        };
        note_access(access);
        Some(access)
    })
}

// Unlike fetch and pipeline costs, bus charges are already visible to
// Count inside the turn, including across a dynamic block boundary.
fn drain_stalls() -> u32 {
    let cpu = fn64_cpu_runtime::runtime::cpu_stall_cycles();
    let all = take_mmio_stall_cycles();
    BUS_STALL.set(BUS_STALL.get() + (all - cpu));
    all
}

fn note_access(access: Access) {
    fn64_cpu_runtime::charge_mmio_stall_cycles(access.stall);
    ACCESSES.with_borrow_mut(|log| log.push(access));
}

fn note_made_up(write: bool, address: u64, value: u32) {
    let value = Some(value);
    let stall = DEVICE_COST.get();
    note_access(Access {
        write,
        address,
        value,
        stall,
    });
}

fn device_read(address: u64) -> Option<u32> {
    if let Some(access) = replayed(false, address, None) {
        let value = access.value?;
        DEVICES.with_borrow_mut(|log| log.push(('r', address, value)));
        return Some(value);
    }
    DEVICE.contains(&address).then(|| {
        DEVICES.with_borrow_mut(|log| {
            let value = 0x8000_1000 + address as u32 % 0x1000 + log.len() as u32;
            log.push(('r', address, value));
            note_made_up(false, address, value);
            value
        })
    })
}

fn device_write(address: u64, value: u32) -> bool {
    if let Some(access) = replayed(true, address, Some(value)) {
        if access.value.is_some() {
            DEVICES.with_borrow_mut(|log| log.push(('w', address, value)));
        }
        return access.value.is_some();
    }
    let device = DEVICE.contains(&address);
    if device {
        DEVICES.with_borrow_mut(|log| log.push(('w', address, value)));
        note_made_up(true, address, value);
    }
    device
}

/// Where control goes, without who decides it: a lane resolves only targets
/// inside its own words, and stops for its own reasons in straight code.
fn left_through(exit: &BlockExit) -> String {
    match exit {
        BlockExit::Transfer(key)
        | BlockExit::Checkpoint(key)
        | BlockExit::ImageChanged { at: key, .. } => format!("to {}", key.pc),
        BlockExit::ResolveTransfer { target_pc, .. } => format!("to {target_pc}"),
        BlockExit::Yield(key) => format!("yield {}", key.pc),
        BlockExit::ResolveCall {
            target_pc, resume, ..
        } => format!("call {target_pc} {}", resume.pc),
        BlockExit::WideTransfer { .. } => "to wide code".to_owned(),
        BlockExit::Fault(fault) => format!("fault {} {:?}", fault.at.pc, fault.kind),
        BlockExit::ExecutableWrite { resume, .. } => format!("to {}", resume.pc),
        other => format!("{other:?}"),
    }
}

fn goes_on_at(exit: &BlockExit) -> Option<u32> {
    match exit {
        BlockExit::ImageChanged { at, .. } => Some(at.pc.get()),
        BlockExit::ExecutableWrite { resume, .. } => Some(resume.pc.get()),
        exit => next_pc(&BlockRun::new(*exit, 0)),
    }
}

fn note_write(event: GuestWriteEvent) {
    WRITES.with_borrow_mut(|log| log.push(event));
}

impl Machine {
    /// Run `turn` from this state. Nothing of the other lane is left over.
    fn lane(
        mut self,
        turn: impl FnOnce(&mut RecompContext, &mut Rdram) -> (BlockExit, u32, u32, u32),
    ) -> Left {
        cpi::restore_icache_tags(&self.icache.as_slice().try_into().unwrap());
        cpi::restore_dcache_tags(&self.dcache.as_slice().try_into().unwrap());
        take_mmio_stall_cycles();
        fn64_cpu_runtime::discard_executable_write_boundary();
        fn64_cpu_runtime::take_interrupt_window_boundary();
        fn64_cpu_runtime::take_native_image_lookup();
        DEVICES.with_borrow_mut(Vec::clear);
        BUS_STALL.set(0);
        ACCESSES.with_borrow_mut(Vec::clear);
        let log = self.log.clone();
        LEVELS.set(log.iter().flat_map(|log| log.levels.clone()).collect());
        REPLAY.set(log.map(|log| log.accesses.into()));
        WRITES.with_borrow_mut(Vec::clear);
        let (count, compare) = (self.ctx.cop0_count, self.ctx.cop0_compare);
        self.ctx
            .synchronize_cop0_timing(count, self.count_phase, compare);
        let epoch = fn64_cpu_runtime::guest_write_epoch();
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            turn(&mut self.ctx, &mut Rdram::new(&mut self.storage))
        }));
        let epoch = fn64_cpu_runtime::guest_write_epoch() - epoch;
        let window = Some(fn64_cpu_runtime::take_interrupt_window_boundary());
        let requests = [
            fn64_cpu_runtime::take_executable_write_boundary(),
            fn64_cpu_runtime::take_native_image_lookup(),
            false,
        ];
        let owed = drain_stalls();
        self.icache = cpi::icache_tags().to_vec();
        self.dcache = cpi::dcache_tags().to_vec();
        let (raw, retired, stall, blocks) = match ran {
            Ok((exit, retired, stall, blocks)) => (Ok(exit), retired, stall + owed, blocks),
            Err(payload) => {
                let text = payload.downcast_ref::<String>().cloned();
                let text =
                    text.unwrap_or_else(|| (*payload.downcast::<&str>().unwrap()).to_owned());
                (Err(text), 0, owed, 0)
            }
        };
        Left {
            retired,
            stall,
            bus_stall: BUS_STALL.get(),
            blocks,
            first_block: None,
            exit: (raw.as_ref()).map_or_else(|panic| format!("panic: {panic}"), left_through),
            next: raw.as_ref().ok().and_then(goes_on_at),
            raw,
            devices: DEVICES.take(),
            accesses: ACCESSES.take(),
            writes: WRITES.take(),
            epoch,
            half_count: half_count(&self.ctx),
            window,
            requests,
            machine: self,
        }
    }
}

/// Whether one more cycle steps Count. No stall may be open.
fn half_count(ctx: &RecompContext) -> bool {
    ctx.read_cop0_count_interior(1) != ctx.read_cop0_count_interior(0)
}

/// One turn: where it starts, and how much it may retire.
struct Start<'a> {
    program: &'a Program,
    machine: &'a Machine,
    pc: u32,
    budget: u32,
}

impl Start<'_> {
    fn key(&self, pc: u32) -> ExecutionKey {
        ExecutionKey::new(self.program.bank, GuestPc::new(pc))
    }

    /// The word that was compiled, or would be.
    fn word(&self, pc: u32) -> u32 {
        let at = pc.wrapping_sub(self.program.code_va) as usize / 4;
        self.program.code.get(at).copied().unwrap_or(0)
    }

    fn has_slot(&self, pc: u32) -> bool {
        fn64_cpu_runtime::decode(self.word(pc)).has_delay_slot()
    }

    /// Whether the word at `pc` is the slot of a transfer in this turn.
    fn in_slot(&self, pc: u32) -> bool {
        pc > self.pc && self.has_slot(pc - 4)
    }

    /// Whether the last of `retired` instructions is a slot or ERET.
    fn ends_in_transfer(&self, retired: u32) -> bool {
        let last = self.pc + 4 * retired - 4;
        self.in_slot(last) || self.word(last) == ERET
    }

    /// Whether `left` ended at a transfer with another in its slot. That leaves
    /// the bank, except to one of the two words themselves, and stalls for what it
    /// runs at the first one's target, which `tests/cop0_registers.rs` measures.
    fn ends_in_chain(&self, left: &Left) -> bool {
        (2..=left.retired.min(3)).any(|back| {
            let pc = self.pc + 4 * (left.retired - back);
            self.has_slot(pc)
                && fn64_cpu_runtime::decode(self.word(pc + 4)).is_prohibited_in_delay_slot()
        })
    }

    /// The state in which the turn starts, as if a lane had stopped at once.
    fn untouched(&self) -> Left {
        let stay = BlockExit::Checkpoint(self.key(self.pc));
        self.machine.clone().lane(|_, _| (stay, 0, 0, 1))
    }

    fn native(&self, shard: &Shard) -> Left {
        let left = self.machine.clone().lane(|ctx, mem| {
            let budget = InstructionBudget::new(self.budget).unwrap();
            fn64_cpu_runtime::charge_cpu_stall_cycles(self.machine.open);
            let run = (shard.run)(self.key(self.pc), budget, ctx, mem);
            (run.exit, run.instructions, drain_stalls(), 1)
        });
        self.served(self.unopened(left), self.budget)
    }

    /// `left` without the stalls that were open before the turn.
    fn unopened(&self, mut left: Left) -> Left {
        left.stall -= self.machine.open;
        left
    }

    /// `left` with the request that its checkpoint served, given `limit`.
    fn served(&self, mut left: Left, limit: u32) -> Left {
        if let Ok(BlockExit::Checkpoint(_)) = left.raw {
            left.requests[2] = left.window == Some(true);
            left.window = self.room(left.retired, limit).then_some(true);
        }
        left
    }

    /// Whether the next instruction, with its slot, fits behind `retired`.
    fn room(&self, retired: u32, limit: u32) -> bool {
        let pair = self.has_slot(self.pc + 4 * retired);
        retired + 1 + u32::from(pair) <= limit
    }

    /// Dynamic blocks as long as the code runs straight on, within the budget of
    /// the turn or up to `until`. A Count read adds the open stalls, so the
    /// instructions before a block are put there while it runs, and Count itself
    /// is never touched. Their own stalls are left out: a native turn books those
    /// at its end. What a cut does to time is the subject of the ABI clock oracle
    /// (#1096).
    fn dynamic(&self, catalog: &mut DynamicMappedUnitCatalogV1, until: Option<u32>) -> Left {
        let limit = until.unwrap_or(self.budget);
        let passed = std::cell::Cell::new(0);
        let window = std::cell::Cell::new(false);
        let first_block = std::cell::Cell::new(None);
        let mut left = self.machine.clone().lane(|ctx, mem| {
            let (mut pc, mut done, mut stall, mut blocks) = (self.pc, 0, 0, 0);
            loop {
                passed.set(self.machine.open + BUS_STALL.get() + done);
                fn64_cpu_runtime::charge_cpu_stall_cycles(passed.get());
                let block = catalog.activate_and_run_basic_block_view(
                    self.key(pc),
                    InstructionBudget::new(limit - done).unwrap(),
                    ctx,
                    mem,
                    |_| false,
                    |_| false,
                );
                let run = match block {
                    Ok(block) => block.run,
                    Err(DynamicMappedErrorV1::Fetch {
                        fault,
                        attempted_instructions,
                    }) => BlockRun::new(BlockExit::Fault(fault), attempted_instructions),
                    Err(error) => panic!("the dynamic lane admits the block: {error:?}"),
                };
                done += run.instructions;
                stall += drain_stalls() - passed.take();
                // Not a block: a pair that does not fit.
                let stayed = run.instructions == 0 && matches!(run.exit, BlockExit::Checkpoint(_));
                blocks += u32::from(!stayed);
                // A block that stops with room for more served a request inside it.
                let served = matches!(run.exit, BlockExit::Checkpoint(_)) && self.room(done, limit);
                window.set(served || fn64_cpu_runtime::take_interrupt_window_boundary());
                let straight_on = matches!(
                    run.exit,
                    BlockExit::Transfer(_)
                        | BlockExit::ResolveTransfer { .. }
                        | BlockExit::Checkpoint(_)
                ) && goes_on_at(&run.exit) == Some(self.pc + 4 * done)
                    && run.instructions > 0
                    && !self.ends_in_transfer(done);
                if !straight_on || window.get() || done >= limit {
                    return (run.exit, done, stall, blocks);
                }
                pc = self.pc + 4 * done;
                first_block.set(first_block.get().or(Some(done)));
            }
        });
        left.first_block = first_block.get();
        // Both are left over only if the last block panicked.
        left.stall -= passed.get();
        left.window = Some(window.get() || left.window == Some(true));
        left
    }

    /// The instructions of the dynamic lane without its fetch, which is what
    /// refuses a turn outside kernel mode.
    fn unfetched(&self, until: Option<u32>) -> Left {
        let (start, words) = (GuestPc::new(self.program.code_va), self.program.code);
        let mut code = CodeCatalog::new();
        code.register(CodeBank::new(self.program.bank, start, words.to_vec()).unwrap())
            .unwrap();
        let limit = until.unwrap_or(self.budget);
        let left = self.machine.clone().lane(|ctx, mem| {
            let budget = InstructionBudget::new(limit).unwrap();
            fn64_cpu_runtime::charge_cpu_stall_cycles(self.machine.open);
            let run = run_bank(
                &code,
                self.program.bank,
                self.key(self.pc),
                budget,
                ctx,
                mem,
            );
            let run = run.unwrap_or_else(|op| {
                let before = self.retired_before(op.at.pc.get());
                BlockRun::new(BlockExit::Fault(op.into_cpu_fault()), before)
            });
            (run.exit, run.instructions, drain_stalls(), 1)
        });
        self.served(self.unopened(left), limit)
    }

    /// The state after the first `retired` instructions, which run straight on.
    fn after(&self, catalog: &mut DynamicMappedUnitCatalogV1, retired: u32) -> Left {
        if retired == 0 {
            return self.untouched();
        }
        if self.machine.ctx.in_kernel_mode() {
            self.dynamic(catalog, Some(retired))
        } else {
            self.unfetched(Some(retired))
        }
    }

    /// What retired in front of the instruction at `pc`. A pair retires as one.
    fn retired_before(&self, pc: u32) -> u32 {
        (pc - self.pc) / 4 - u32::from(self.in_slot(pc))
    }

    /// Whether the resident program holds `pc`.
    fn compiled(&self, pc: u32) -> bool {
        let (first, last) = (&self.program.shards[0], self.program.shards.last().unwrap());
        (first.start..last.end).contains(&pc)
    }

    /// Whether a resident turn may end like `left`, seen without the dynamic lane.
    /// Returns how far that lane has to go where only native code ends the turn.
    /// The comparison itself takes all exits that go on at one address as equal.
    fn native_end(&self, left: &Left, shard: &Shard) -> Result<Option<u32>, String> {
        let Ok(exit) = &left.raw else {
            return Ok(None);
        };
        let bank = self.program.bank;
        let next = self.pc + 4 * left.retired;
        let straight = left.retired == 0 || !self.ends_in_transfer(left.retired);
        // A target inside the program is proven. ERET proves none.
        let eret = left.retired > 0 && self.word(next - 4) == ERET;
        let proven = |pc: GuestPc| pc.is_instruction_aligned() && self.compiled(pc.get()) && !eret;
        // Where the target is no instruction address, JR and JALR have to fetch
        // it. ERET leaves that to the next turn.
        let resolvable = |pc: GuestPc| pc.is_instruction_aligned() || eret;
        let shard_ends = straight && left.retired > 0 && next == shard.end;
        let (holds, until) = match *exit {
            BlockExit::ImageChanged { at, miss } => {
                let mut storage = left.machine.storage.clone();
                let mem = Rdram::new(&mut storage);
                let changed = |pc: u32| {
                    let (at, word) = (GuestPc::new(pc), self.word(pc));
                    fn64_cpu_runtime::verify_precompiled_instruction_word(bank, at, word, &mem)
                        .err()
                };
                let runs_slot = self.has_slot(next) && !self.annuls_slot(next, &left.machine.ctx);
                let found = changed(next).or_else(|| changed(next + 4).filter(|_| runs_slot));
                let holds = straight && at == self.key(next) && found == Some(miss);
                (holds, Some(left.retired))
            }
            // The budget is spent, or a request is served.
            BlockExit::Checkpoint(at) if straight => {
                let served = left.window == Some(true) && left.retired > 0;
                let spent = !self.room(left.retired, self.budget);
                (at == self.key(next) && (served || spent), None)
            }
            // There is no room to fetch the target of JR or JALR.
            BlockExit::Checkpoint(at) => {
                let jumps = matches!(self.word(next - 8) & 0xfc00_003f, 8 | 9);
                let spent = left.retired == self.budget;
                (
                    at.bank == bank && !at.pc.is_instruction_aligned() && jumps && spent,
                    None,
                )
            }
            BlockExit::Transfer(to) => {
                // `run_jump_chain` proves its own two words, compiled or not. The
                // live program looks up the target of either exit in the same way.
                let own = self.ends_in_chain(left) && to == self.key(next - 4);
                let holds =
                    to.bank == bank && (own || proven(to.pc)) && (!straight || shard_ends);
                (holds, shard_ends.then_some(left.retired))
            }
            BlockExit::ResolveTransfer {
                source_bank,
                target_pc,
            } => {
                let holds = source_bank == bank
                    && (self.ends_in_chain(left) || !proven(target_pc))
                    && resolvable(target_pc)
                    && (!straight || shard_ends);
                (holds, shard_ends.then_some(left.retired))
            }
            BlockExit::ResolveCall {
                source_bank,
                target_pc,
                resume,
            } => {
                let banks = source_bank == bank && resume.bank == bank;
                (banks && resolvable(target_pc) && !straight, None)
            }
            BlockExit::Yield(at) => (at.bank == bank && !straight, None),
            BlockExit::WideTransfer { source_bank } => (source_bank == bank && !straight, None),
            // A live program stops behind a store into code that it keeps.
            BlockExit::ExecutableWrite { resume, .. } if self.machine.log.is_some() => {
                let goes_on = !straight || resume == self.key(next);
                let stored = left.retired > 0 && !left.writes.is_empty();
                (goes_on && stored, straight.then_some(left.retired))
            }
            // Only JR leaves through the return address of a thread.
            BlockExit::ThreadReturn => {
                let returns = !straight && self.word(next - 8) & 0xfc00_003f == 8;
                (returns, None)
            }
            BlockExit::Fault(fault) => (fault.at.bank == bank, None),
            _ => (false, None),
        };
        if holds && left.retired <= self.budget {
            Ok(until)
        } else {
            Err(format!("no reason to stop: {} {exit:?}", left.brief()))
        }
    }

    /// The first byte that `left` changed outside the stores it declared. The live
    /// program keeps native code by those declarations, and both lanes share the
    /// functions that make them.
    fn undeclared(&self, left: &Left) -> Option<u32> {
        changed_bytes(&self.machine.storage, &left.machine.storage).find(|&byte| {
            !left.writes.iter().any(|write| {
                let (start, len) = write.range();
                (start..start + len).contains(&byte)
            })
        })
    }

    /// The time of the instructions that `left` ran, booked at once from the cost
    /// tables, as a resident turn without a CACHE does it.
    fn timed(&self, left: &Left) -> Left {
        let unfetched = left
            .fault()
            .is_some_and(|fault| !fault.at.pc.is_instruction_aligned());
        let fetched = left.retired - u32::from(unfetched);
        let words: Vec<_> = (0..fetched).map(|n| self.word(self.pc + 4 * n)).collect();
        let stall = words.iter().map(|&word| cpi::own_stall(word)).sum::<u32>()
            + words
                .windows(2)
                .map(|pair| cpi::interlock_stall(pair[0], pair[1]))
                .sum::<u32>();
        let stay = BlockExit::Checkpoint(self.key(self.pc));
        self.machine.clone().lane(|_, _| {
            cpi::charge_turn(self.pc, fetched, stall);
            (stay, 0, 0, 1)
        })
    }

    /// Whether the likely branch at `pc` skips its slot.
    fn annuls_slot(&self, pc: u32, ctx: &RecompContext) -> bool {
        let word = self.word(pc);
        fn64_cpu_runtime::decode(word).is_branch_likely() && !taken(word, ctx)
    }

    /// The traps that ran and were not taken, since the last write to Wired.
    fn untaken_traps(&self, catalog: &mut DynamicMappedUnitCatalogV1, left: &Left) -> u32 {
        let end = match left.fault() {
            Some(CpuFault { at, .. }) if at.pc.get() & 3 != 0 => left.retired - 1,
            Some(CpuFault { at, .. }) => (at.pc.get() - self.pc) / 4,
            None => left.retired,
        };
        let mut untaken = 0;
        for index in 0..end {
            let pc = self.pc + 4 * index;
            let word = self.word(pc);
            if word & 0xffe0_f800 == 0x4080_3000 {
                untaken = 0;
            }
            if is_conditional_trap(word) {
                let annulled = self.in_slot(pc) && {
                    let before = self.after(catalog, index - 1);
                    self.annuls_slot(pc - 4, &before.machine.ctx)
                };
                untaken += u32::from(!annulled);
            }
        }
        untaken
    }
}

/// The names of everything that differs in what the lanes left behind.
fn state_that_differs(a: &Left, b: &Left) -> std::collections::BTreeSet<String> {
    let [x, y] = [a, b].map(|left| left.machine.ctx.evidence_snapshot_v1());
    let mut names = registers_that_differ(&x, &y);
    let [x, y] = [a, b].map(|left| left.machine.ctx.clone().take_cop0_timing_writes());
    for (name, differs) in [
        ("count phase", a.half_count != b.half_count),
        ("timing writes", x != y),
        ("devices", a.devices != b.devices),
        ("writes", a.writes != b.writes || a.epoch != b.epoch),
        ("executable write", a.requests[0] != b.requests[0]),
        ("image lookup", a.requests[1] != b.requests[1]),
        ("open window", a.requests[2] != b.requests[2]),
        ("memory", a.machine.storage != b.machine.storage),
    ] {
        if differs {
            names.insert(name.to_owned());
        }
    }
    names
}

/// The names of all registers that differ.
fn registers_that_differ(
    a: &RecompContextEvidenceSnapshotV1,
    b: &RecompContextEvidenceSnapshotV1,
) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    // What is left of `b` once every named difference is taken away.
    let mut rest = b.clone();
    for reg in 0..32 {
        if a.gprs[reg] != b.gprs[reg] {
            names.insert(format!("r{reg}"));
        }
        if a.physical_fgrs[reg] != b.physical_fgrs[reg] {
            names.insert(format!("f{reg}"));
        }
    }
    (rest.gprs, rest.physical_fgrs) = (a.gprs, a.physical_fgrs);
    macro_rules! compare {
        ($($name:literal $field:ident),*) => {$(
            if a.$field != b.$field {
                names.insert($name.to_owned());
                rest.$field = a.$field;
            }
        )*};
    }
    compare!(
        "hi" hi, "lo" lo, "fcsr" fcsr, "epc" cop0_epc, "cause" cop0_cause, "status" cop0_status,
        "badvaddr" cop0_badvaddr, "count" cop0_count, "random" cop0_random_phase
    );
    if *a != rest {
        names.insert("another register".to_owned());
    }
    names
}

/// Where the two lanes are known to disagree. #1057 tracks all of these except
/// Count in a delay slot, which is #1096. A fix has to remove its class, whose
/// scenario fails once the lanes agree. Pages are from the VR4300 User's Manual
/// (U10504EJ7V0UM00).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    /// The dynamic lane evaluates BC1 while COP1 is unusable. The manual has
    /// Coprocessor Unusable with CE = 1, as the resident lane (6.4.12, p. 193).
    Cop1BranchWithoutCop1,
    /// The dynamic lane does not step Random for a trap that is not taken. In
    /// the manual every executed instruction steps it, as in the resident lane.
    RandomAfterUntakenTrap,
    /// Resident code runs in user and supervisor mode. The manual has an address
    /// error on the fetch, as the dynamic lane (6.4.7, p. 186). How soon after
    /// the MTC0 that changes the mode is open.
    UserMode,
    /// Count in a delay slot: the resident lane counts the pair, the dynamic
    /// lane does not. No document settles it (#1096).
    CountInDelaySlot,
    /// The resident lane panics at an instruction neither lane models, where the
    /// dynamic lane has a typed fault.
    Unsupported,
    /// The resident lane panics where code runs past memory, and the dynamic
    /// lane has a typed fault.
    CodeOutsideMemory,
    /// The resident lane refuses the target, the dynamic lane its fetch.
    NoDeviceTarget,
}

/// The known difference that explains all of `found`, and nothing less exact.
fn known(
    start: &Start,
    catalog: &mut DynamicMappedUnitCatalogV1,
    native: &Left,
    dynamic: &Left,
    found: &TurnDifference,
    until: Option<u32>,
) -> Option<Known> {
    // The turn starts outside kernel mode, or a write to Status leaves it.
    let left_at = if start.machine.ctx.in_kernel_mode() {
        let at = dynamic.fault().map(|fault| fault.at.pc.get());
        at.filter(|&pc| pc > start.pc && writes_status(start.word(pc - 4)))
    } else {
        Some(start.pc)
    };
    let refused = left_at
        .map(|pc| (pc, start.after(catalog, (pc - start.pc) / 4)))
        .filter(|(_, before)| !before.machine.ctx.in_kernel_mode());
    let Some((pc, before)) = refused else {
        return known_instruction(start, catalog, native, dynamic, found);
    };
    // The dynamic lane raises the address error and does nothing else.
    let refusal = CpuFault::instruction_address_error(start.key(pc));
    let refused = before.raising(refusal, (pc - start.pc) / 4 + 1);
    if !compare_turn(dynamic, &refused, false).is_empty() {
        return None;
    }
    // The native lane does what the instructions do in that mode.
    let reference = start.unfetched(until);
    let ran = compare_turn(native, &reference, true);
    let instructions =
        ran.is_empty() || known_instruction(start, catalog, native, &reference, &ran).is_some();
    instructions.then_some(Known::UserMode)
}

/// The same for the instructions of a turn that both lanes ran.
fn known_instruction(
    start: &Start,
    catalog: &mut DynamicMappedUnitCatalogV1,
    native: &Left,
    dynamic: &Left,
    found: &TurnDifference,
) -> Option<Known> {
    if let Err(panic) = &native.raw {
        return known_panic(start, native, dynamic, panic);
    }
    if !found.time.is_empty() {
        return None;
    }
    let only = |name: &str| found.machine.len() == 1 && found.machine.contains(name);
    let end = start.pc + 4 * native.retired;
    let [a, b] = [native, dynamic].map(|left| left.machine.ctx.evidence_snapshot_v1());
    if only("random") {
        let steps = start.untaken_traps(catalog, native);
        let span = if b.cop0_wired < 32 {
            32 - b.cop0_wired
        } else {
            96 - b.cop0_wired
        };
        let stepped = (b.cop0_random_phase + steps) % span;
        return (a.cop0_random_phase == stepped).then_some(Known::RandomAfterUntakenTrap);
    }
    if native.retired < 2 || !start.in_slot(end - 4) {
        return None;
    }
    let slot = start.word(end - 4);
    // MFC0 or DMFC0 of Count.
    if slot & 0xffc0_ffff == 0x4000_4800 {
        let before = start.after(catalog, native.retired - 2);
        let ctx = &before.machine.ctx;
        // Both values follow from the state in front of the pair.
        let count = |retired: u32| {
            let open = start.machine.open + before.bus_stall;
            let elapsed = u32::from(before.half_count) + open + retired;
            let count = ctx.cop0_count.wrapping_add(elapsed / 2);
            if slot >> 21 & 1 == 1 {
                count.into()
            } else {
                count as i32 as i64 as u64
            }
        };
        let rt = (slot >> 16 & 31) as usize;
        return (only(&format!("r{rt}"))
            && !start.annuls_slot(end - 8, ctx)
            && a.gprs[rt] == count(native.retired)
            && b.gprs[rt] == count(native.retired - 2))
        .then_some(Known::CountInDelaySlot);
    }
    let CpuFault {
        at,
        kind: CpuFaultKind::UnbackedTransferTarget { region },
    } = native.fault()?
    else {
        return None;
    };
    let jump = start.word(end - 8);
    let target = (end - 4) & 0xf000_0000 | (jump & 0x03ff_ffff) << 2;
    let goes = match dynamic.raw {
        Ok(BlockExit::ResolveTransfer { target_pc, .. }) => jump >> 26 == 2 && target_pc == at.pc,
        Ok(BlockExit::ResolveCall {
            target_pc, resume, ..
        }) => jump >> 26 == 3 && target_pc == at.pc && resume.pc.get() == end,
        _ => false,
    };
    let refuses = at == start.key(target) && Some(region) == UnbackedFetchRegion::classify(target);
    (only("exit") && refuses && goes).then_some(Known::NoDeviceTarget)
}

/// The native lane panicked. Until then it did what the dynamic lane did, which
/// has a typed fault for the same instruction.
fn known_panic(start: &Start, native: &Left, dynamic: &Left, panic: &str) -> Option<Known> {
    let fault = dynamic.fault()?;
    let pc = fault.at.pc.get();
    let word = start.word(pc);
    if !state_that_differs(native, dynamic).is_empty() {
        return None;
    }
    let before = start.retired_before(pc);
    match fault.kind {
        CpuFaultKind::UnsupportedInstruction { word: named }
            if named == word && dynamic.retired == before =>
        {
            (unsupported(word).as_deref() == Some(panic)).then_some(Known::Unsupported)
        }
        CpuFaultKind::UnmappedPhysicalInstruction { physical_address } => {
            let (end, len) = (physical_address + 4, native.machine.storage.len());
            let past = format!("range end index {end} out of range for slice of length {len}");
            (physical_address == pc & 0x1fff_ffff
                && dynamic.retired == before
                && end as usize > len
                && panic == past)
                .then_some(Known::CodeOutsideMemory)
        }
        _ => None,
    }
}

/// What the resident lane says of an instruction that neither lane models.
fn unsupported(word: u32) -> Option<String> {
    matches!(word >> 26, 0x32 | 0x36 | 0x3a | 0x3e)
        .then(|| "COP2 load or store in recompiled code is not modeled".to_owned())
}

/// Where the runtime has no model, whichever lane calls it.
fn neither_lane_models(panic: &str) -> bool {
    panic.starts_with("TLBP found multiple matching entries;")
}

/// Whether the conditional branch `word` is taken. Any other transfer is.
fn taken(word: u32, ctx: &RecompContext) -> bool {
    let [rs, rt] = [21, 16].map(|at| ctx.r((word >> at & 31) as u8) as i64);
    let when = word >> 16 & 1 == 1;
    match word >> 26 {
        0x01 => (rs >= 0) == when,
        0x04 | 0x14 => rs == rt,
        0x05 | 0x15 => rs != rt,
        0x06 | 0x16 => rs <= 0,
        0x07 | 0x17 => rs > 0,
        0x10 => ctx.cop0_cond == when,
        0x11 => ctx.fpu_cond == when,
        _ => true,
    }
}

/// Whether `word` is MTC0 or DMTC0 to Status.
fn writes_status(word: u32) -> bool {
    word & 0xffc0_f800 == 0x4080_6000
}

fn is_conditional_trap(word: u32) -> bool {
    match word >> 26 {
        0 => matches!(word & 0x3f, 0x30..=0x34 | 0x36),
        1 => matches!(word >> 16 & 31, 0x08..=0x0c | 0x0e),
        _ => false,
    }
}

impl TurnDifference {
    fn is_empty(&self) -> bool {
        self.machine.is_empty() && self.time.is_empty()
    }

    /// The dynamic lane loses a stall where it cuts a run (#1096).
    fn compare_time(&mut self, native: &Left, dynamic: &Left) {
        if dynamic.blocks != 1 {
            return;
        }
        if native.stall != dynamic.stall {
            self.time.insert("stall".to_owned());
        }
        if native.machine.icache != dynamic.machine.icache {
            self.time.insert("icache".to_owned());
        }
    }
}

/// Whether entering `fault` from `ctx` sets what the manual says and nothing else
/// (U10504EJ7V0UM00, 6.3), with the registers of `docs/HARDWARE-AMBIGUITY.md`,
/// entry 34. The runtime does that for both lanes alike.
fn enters_rightly(ctx: &RecompContext, fault: CpuFault) -> bool {
    let CpuFaultKind::Exception {
        exception,
        epc,
        branch_delay,
        bad_vaddr,
        coprocessor,
        ..
    } = fault.kind
    else {
        return true;
    };
    let code = match exception {
        CpuException::AddressErrorLoad => 4,
        CpuException::AddressErrorStore => 5,
        CpuException::Syscall => 8,
        CpuException::Breakpoint => 9,
        CpuException::ReservedInstruction => 10,
        CpuException::CoprocessorUnusable => 11,
        CpuException::IntegerOverflow => 12,
        CpuException::Trap => 13,
        CpuException::FloatingPoint => 15,
        other => panic!("no script maps memory, but {other:?}"),
    };
    let mut entered = ctx.clone();
    let vector = fault.enter_exception(&mut entered);
    let mut expected = ctx.evidence_snapshot_v1();
    let nested = expected.cop0_status & 1 << 1 != 0;
    if !nested {
        expected.cop0_epc = epc.sign_extended();
        expected.cop0_cause = expected.cop0_cause & !(1 << 31) | u32::from(branch_delay) << 31;
    }
    let unit = u32::from(coprocessor.unwrap_or(0));
    expected.cop0_cause = expected.cop0_cause & !(3 << 28 | 0x1f << 2) | unit << 28 | code << 2;
    if let Some(bad_vaddr) = bad_vaddr {
        let field = |register: u64, bits: u64, page: u64| register & !bits | page & bits;
        expected.cop0_badvaddr = bad_vaddr;
        expected.cop0_context = field(expected.cop0_context, 0x007f_fff0, bad_vaddr >> 9);
        let region = bad_vaddr >> 62 << 31;
        let page = region | bad_vaddr >> 9 & 0x7fff_fff0;
        expected.cop0_xcontext = field(expected.cop0_xcontext, 0x1_ffff_fff0, page);
        expected.cop0_entry_hi = field(expected.cop0_entry_hi, 0xc000_00ff_ffff_e000, bad_vaddr);
    }
    expected.cop0_status |= 1 << 1;
    let base = if expected.cop0_status & 1 << 22 == 0 {
        0x8000_0180
    } else {
        0xbfc0_0380
    };
    vector == Some(GuestPc::new(base)) && entered.evidence_snapshot_v1() == expected
}

/// Everything that differs. `untimed` leaves time out.
fn compare_turn(native: &Left, dynamic: &Left, untimed: bool) -> TurnDifference {
    let mut found = TurnDifference {
        machine: state_that_differs(native, dynamic),
        ..TurnDifference::default()
    };
    let mut differ = |name: &str, differs: bool| {
        if differs {
            found.machine.insert(name.to_owned());
        }
    };
    differ("exit", native.exit != dynamic.exit);
    if native.raw.is_err() || dynamic.raw.is_err() {
        return found;
    }
    differ("retired", native.retired != dynamic.retired);
    if let (Some(native), Some(dynamic)) = (native.window, dynamic.window) {
        differ("interrupt window", native != dynamic);
    }
    if !untimed {
        if native.machine.dcache != dynamic.machine.dcache || native.bus_stall != dynamic.bus_stall {
            found.time.insert("dcache or bus".to_owned());
        }
        found.compare_time(native, dynamic);
    }
    found
}

/// Turns of one script that ran natively, and the words they retired.
#[derive(Default)]
struct Seen {
    turns: u32,
    native: u32,
    /// Turns that the dynamic lane needed more than one block for.
    longer: u32,
    /// Device accesses of native turns.
    accesses: u32,
    words: Vec<bool>,
    /// For each word how far into its turn it retired at most, where the dynamic
    /// lane ran it in a later block than the first.
    later_block: Vec<Option<u32>>,
}

/// What a report calls the turn, and that it stopped for no valid reason.
fn stop(at: &str, reason: String) -> (String, TurnDifference) {
    let mut found = TurnDifference::default();
    found.machine.insert("stop".to_owned());
    (format!("{at}: {reason}"), found)
}

/// Compare what a native turn of `shard` left behind with the dynamic lane, which
/// runs here from the same state. `false` if the native lane refused the entry and
/// left everything as it was.
fn compare_native(
    start: &Start,
    shard: &Shard,
    native: &Left,
    at: &str,
    catalog: &mut DynamicMappedUnitCatalogV1,
    seen: &mut Seen,
) -> Result<bool, (String, TurnDifference)> {
    let program = start.program;
    let until = start
        .native_end(native, shard)
        .map_err(|reason| stop(at, reason))?;
    if until == Some(0) {
        let touched = compare_turn(native, &start.after(catalog, 0), false);
        if !touched.is_empty() {
            let (machine, time) = (&touched.machine, &touched.time);
            let report = format!("{at}: refused, but left machine {machine:?} time {time:?}");
            return Err((report, touched));
        }
        return Ok(false);
    }
    let dynamic = start.dynamic(catalog, until);
    let first = (start.pc - program.code_va) as usize / 4;
    let end = (first + native.retired as usize).min(program.code.len());
    let words = &program.code[first..end];
    let cache_op = words.iter().any(|word| word >> 26 == 0x2f);
    let mut found = compare_turn(native, &dynamic, false);
    // CACHE cuts a dynamic run and works on the lines fetched up to it.
    if cache_op && found.is_empty() && native.machine.icache != dynamic.machine.icache {
        found.time.insert("icache".to_owned());
    }
    let mut own = TurnDifference::default();
    // A turn books its time at its end, which a panic never reaches. Where
    // only the native lane panics, the other one may owe the time of what
    // it retired.
    let mut timed = match native.raw {
        Ok(_) => start.timed(native),
        Err(_) => start.untouched(),
    };
    timed.stall += native.bus_stall;
    if !start.ends_in_chain(native) && !cache_op {
        own.compare_time(native, &timed);
    }
    for left in [native, &dynamic] {
        if left.raw.is_err() || (native.raw.is_err() && left.retired == 0) {
            if left.stall != left.bus_stall {
                own.time.insert("stall".to_owned());
            }
            // Blocks in front of a panic have fetched.
            if left.first_block.is_none() && left.machine.icache != start.machine.icache {
                own.time.insert("icache".to_owned());
            }
        }
        if (native.raw.is_err() || dynamic.raw.is_err()) && left.window == Some(true) {
            own.machine.insert("open window".to_owned());
        }
        if start.undeclared(left).is_some() {
            own.machine.insert("undeclared write".to_owned());
        }
        let mut faults = left.fault().into_iter();
        if faults.any(|fault| !enters_rightly(&left.machine.ctx, fault)) {
            own.machine.insert("exception entry".to_owned());
        }
    }
    if !own.is_empty() {
        let (machine, time) = (&own.machine, &own.time);
        let report = format!("{at}: by itself machine {machine:?} time {time:?}");
        return Err((report, own));
    }
    if !found.is_empty() {
        found.known = known(start, catalog, native, &dynamic, &found, until);
        let report = format!(
            "{at}\n  dynamic {}\n  native  {}\n  machine {:?} time {:?}",
            dynamic.brief(),
            native.brief(),
            found.machine,
            found.time
        );
        return Err((report, found));
    }
    if native.raw.is_ok() {
        seen.native += 1;
        seen.longer += u32::from(dynamic.blocks > 1);
        for word in first..end.min(seen.words.len()) {
            seen.words[word] = true;
        }
        let later = dynamic.first_block.map_or(end, |ran| first + ran as usize);
        for word in later..end.min(seen.later_block.len()) {
            let at = Some((word - first) as u32);
            seen.later_block[word] = seen.later_block[word].max(at);
        }
    }
    Ok(true)
}

/// Run `script`, each native turn in both lanes from one state. The first turn
/// that differs ends it.
fn compare_resident(
    program: &Program,
    catalog: &mut DynamicMappedUnitCatalogV1,
    script: &Script,
    count_phase: u8,
    seen: &mut Seen,
) -> Result<Machine, (String, TurnDifference)> {
    let mut machine = Machine {
        ctx: context(program, script),
        storage: memory(program, script),
        icache: cpi::icache_tags().to_vec(),
        dcache: cpi::dcache_tags().to_vec(),
        count_phase,
        open: 0,
        log: None,
    };
    let mut live = script.live.map(Rng);
    let code_end = program.code_va + 4 * program.code.len() as u32;
    let mut budgets = script.budgets.map(Rng);
    let (mut turn, mut done, mut pc) = (0, 0, script.entry);
    while done < script.instructions && (program.code_va..code_end).contains(&pc) {
        for &(_, at, word) in script.later.iter().filter(|(when, ..)| *when == turn) {
            Rdram::new(&mut machine.storage).store_w(direct(at), word);
        }
        // As the live clock does before each slice.
        machine.ctx.take_cop0_timing_writes();
        if let Some(rng) = &mut live {
            machine.open = rng.below(50);
            DEVICE_COST.set(1 + rng.below(40));
        }
        let tight = budgets
            .as_mut()
            .and_then(|rng| (rng.below(4) == 0).then(|| (1 + rng.below(90)).max(2)));
        let limit = script.instructions - done;
        let first = program.code[(pc - program.code_va) as usize / 4];
        let pair = fn64_cpu_runtime::decode(first).has_delay_slot();
        let start = Start {
            program,
            machine: &machine,
            pc,
            budget: (tight.unwrap_or(4096).min(limit))
                .min(script.first_budget.filter(|_| turn == 0).unwrap_or(limit))
                .max(1 + u32::from(pair)),
        };
        let at = format!("turn {turn} at {pc:#x} budget {}", start.budget);
        let shard = (program.shards.iter()).find(|shard| (shard.start..shard.end).contains(&pc));
        let native = match shard {
            Some(shard) => {
                let left = start.native(shard);
                let logged = live.is_some().then(|| Machine {
                    log: Some(Log {
                        accesses: left.accesses.clone(),
                        ..Log::default()
                    }),
                    ..machine.clone()
                });
                let start = Start {
                    machine: logged.as_ref().unwrap_or(&machine),
                    ..start
                };
                seen.accesses += left.accesses.len() as u32;
                compare_native(&start, shard, &left, &at, catalog, seen)?.then_some(left)
            }
            None => None,
        };
        let left = match native {
            Some(native) => native,
            // The dynamic lane takes the entry, from the same state.
            None => {
                let dynamic = start.dynamic(catalog, None);
                if let Some(byte) = start.undeclared(&dynamic) {
                    return Err(stop(&at, format!("undeclared write at {byte:#x}")));
                }
                dynamic
            }
        };
        if let Err(panic) = &left.raw {
            if neither_lane_models(panic) {
                break;
            }
            return Err(stop(&at, left.exit));
        }
        seen.turns += 1;
        turn += 1;
        done += left.retired;
        machine = Machine {
            log: None,
            ..left.machine
        };
        if let Ok(BlockExit::Fault(fault)) = left.raw {
            fault.enter_exception(&mut machine.ctx);
        }
        // A live runner charges Count between slices.
        let elapsed = u32::from(machine.count_phase) + left.retired;
        machine.ctx.cop0_count = machine.ctx.cop0_count.wrapping_add(elapsed / 2);
        machine.count_phase = (elapsed % 2) as u8;
        match left.next {
            Some(next) if left.retired > 0 => pc = next,
            _ => break,
        }
    }
    Ok(machine)
}

fn cold_catalog() -> DynamicMappedUnitCatalogV1 {
    cpi::reset_caches();
    fn64_cpu_runtime::set_mmio_hooks(Some(device_read), Some(device_write));
    fn64_cpu_runtime::set_write_observer(Some(note_write));
    DynamicMappedUnitCatalogV1::new([0x5A; 32]).unwrap()
}

/// A turn whose JR goes to the return address of the thread, and one whose JR goes
/// elsewhere, in the program at `program`.
fn run_thread_returns(program: usize) {
    let program = &PROGRAMS[program];
    let (pc, shard) = (program.code_va, &program.shards[0]);
    let mut storage = vec![0; STORAGE];
    for (index, &word) in program.code.iter().enumerate() {
        Rdram::new(&mut storage).store_w(direct(pc + 4 * index as u32), word);
    }
    let mut ctx = RecompContext::new();
    ctx.set_r(31, direct(0x8000_7f00));
    let mut catalog = cold_catalog();
    for returns in [true, false] {
        ctx.set_thread_return_pc(Some(if returns { 0x8000_7f00 } else { 0x8000_7f08 }));
        let machine = Machine {
            ctx: ctx.clone(),
            storage: storage.clone(),
            icache: cpi::icache_tags().to_vec(),
            dcache: cpi::dcache_tags().to_vec(),
            count_phase: 0,
            open: 0,
            log: None,
        };
        let start = Start {
            program,
            machine: &machine,
            pc,
            budget: 64,
        };
        let native = start.native(shard);
        assert_eq!(native.raw == Ok(BlockExit::ThreadReturn), returns);
        let seen = &mut Seen::default();
        let result = compare_native(&start, shard, &native, "thread return", &mut catalog, seen);
        assert!(result.as_ref().is_ok_and(|ran| *ran), "{:?}", result.err().map(|e| e.0));
        println!("{} {}", native.exit, native.retired);
    }
}

thread_local! {
    /// Whether a device store raises the interrupt line.
    static STORES_RAISE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A store to a device, in the middle of a block, that raises the interrupt line
/// or not. Each lane has to stop behind it exactly if it does. The program at
/// `program` stores with its second word.
fn run_raised_line(program: usize) {
    let program = &PROGRAMS[program];
    let (pc, shard) = (program.code_va, &program.shards[0]);
    let mut storage = vec![0; STORAGE];
    for (index, &word) in program.code.iter().enumerate() {
        Rdram::new(&mut storage).store_w(direct(pc + 4 * index as u32), word);
    }
    let mut ctx = RecompContext::new();
    ctx.set_r(29, DEVICE.start);
    ctx.set_r(31, direct(0x8000_7f00));
    let mut catalog = cold_catalog();
    let raised = || STORES_RAISE.get() && ACCESSES.with_borrow(|log| !log.is_empty());
    fn64_cpu_runtime::set_rcp_interrupt_line(Some(raised));
    let machine = Machine {
        ctx,
        storage,
        icache: cpi::icache_tags().to_vec(),
        dcache: cpi::dcache_tags().to_vec(),
        count_phase: 0,
        open: 0,
        log: None,
    };
    for budget in [2, 64] {
        let start = Start {
            program,
            machine: &machine,
            pc,
            budget,
        };
        for (native, dynamic) in [(true, true), (true, false), (false, true), (false, false)] {
            STORES_RAISE.set(native);
            let left = start.native(shard);
            STORES_RAISE.set(dynamic);
            let seen = &mut Seen::default();
            let result = compare_native(&start, shard, &left, "store", &mut catalog, seen);
            let found = result
                .err()
                .map(|(_, found)| found.machine.contains("retired"));
            println!("{budget} {native} {dynamic}: {} {found:?}", left.retired);
        }
    }
}

/// `expected` names the cases that show a known difference.
fn run_resident_cases(cases: &[Case], expected: &[(&str, Known)]) {
    let mut differences = Differences::default();
    let mut seen = Seen::default();
    for (name, _) in expected {
        let named = cases.iter().filter(|case| case.name == *name).count();
        if named != 1 {
            differences.0.push(format!("{name}: {named} cases, not 1"));
        }
    }
    for case in cases {
        let program = &PROGRAMS[case.program];
        let result = compare_resident(program, &mut cold_catalog(), &case.script(), 0, &mut seen);
        let expected = expected.iter().find(|(name, _)| *name == case.name);
        let known = result.as_ref().err().and_then(|(_, found)| found.known);
        if known != expected.map(|(_, known)| *known) || known.is_none() && result.is_err() {
            let report = result
                .err()
                .map_or("no difference".to_owned(), |(report, _)| report);
            differences.0.push(format!(
                "{}: expected {expected:?}, found {known:?}\n  {report}",
                case.name
            ));
            continue;
        }
        // `later` names a turn, and resident turns are longer.
        let Ok(machine) = result else { continue };
        let t1 = machine.ctx.r_u32(9);
        if case.later.is_empty() && t1 != case.t1 {
            differences
                .0
                .push(format!("{}: t1 is {t1}, expected {}", case.name, case.t1));
        }
    }
    println!(
        "turns {} native {} longer {}",
        seen.turns, seen.native, seen.longer
    );
    differences.finish();
}

/// Count a known difference, report any other.
fn sort_out(
    result: Result<Machine, (String, TurnDifference)>,
    label: impl FnOnce() -> String,
    differences: &mut Differences,
    known: &mut std::collections::BTreeMap<Known, u32>,
) {
    if let Err((report, found)) = result {
        match found.known {
            Some(cause) => *known.entry(cause).or_default() += 1,
            None => differences.0.push(format!("{}: {report}", label())),
        }
    }
}

/// The programs and scripts of `run_generated`. `live` gives each turn what it
/// would find in a running game, and the other lane only the log of its devices.
fn run_resident_generated(rounds: u64, live: bool) {
    let mut differences = Differences::default();
    let mut known = std::collections::BTreeMap::new();
    let mut seen = Seen::default();
    for (index, program) in PROGRAMS.iter().enumerate() {
        let mut catalog = cold_catalog();
        for round in 0..rounds {
            let mut rng = generated_rng(index, round);
            let mut script = generated_script(program, &mut rng);
            script.live = live.then(|| u64::from(rng.next()) | 1);
            if rng.below(2) == 0 {
                catalog = cold_catalog();
            }
            let phase = rng.below(2) as u8;
            let result = compare_resident(program, &mut catalog, &script, phase, &mut seen);
            let label = || format!("{} round {round}", program.name);
            sort_out(result, label, &mut differences, &mut known);
        }
    }
    println!(
        "turns {} native {} longer {}",
        seen.turns, seen.native, seen.longer
    );
    if live {
        println!("accesses {}", seen.accesses);
    }
    println!("known {known:?}");
    differences.finish();
}

/// The guest offsets of all bytes that differ, in ascending order.
fn changed_bytes<'a>(before: &'a [u8], after: &'a [u8]) -> impl Iterator<Item = u32> + 'a {
    const CHUNK: usize = 256;
    let chunks = before.chunks(CHUNK).zip(after.chunks(CHUNK)).enumerate();
    chunks
        .filter(|(_, (before, after))| before != after)
        .flat_map(|(chunk, (before, after))| {
            // Each guest word is stored in the byte order of the host.
            let differs = move |at: &usize| before.get(at ^ 3) != after.get(at ^ 3);
            let bytes = (0..before.len()).filter(differs);
            bytes.map(move |at| (chunk * CHUNK + at) as u32)
        })
}

/// What every program of a sweep has to reach, for a test that names it.
enum Reaches {
    Anything,
    /// This word retires natively in a turn from the start of the program, and the
    /// dynamic lane runs it in a later block than the first.
    InLaterBlock(&'static [usize]),
    /// Two stores: name, words, and the bytes of data that it has to change.
    Stores(&'static [[(&'static str, std::ops::Range<u32>, std::ops::Range<u32>); 2]]),
}

/// Sweeps the requested budget of every program from one to twice its length:
/// `instructions` is the budget of the first turn, and what is left of it that of
/// each later one. A pair cannot be cut inside, so a turn that starts with one
/// gets at least two.
/// Only `expected` may differ, and each program has to reach what `reaches` names.
fn run_resident_cuts(registers: Registers, expected: &[Known], reaches: Reaches) {
    let mut differences = Differences::default();
    let mut known = std::collections::BTreeMap::new();
    let mut seen = Seen::default();
    let mut reached = 0;
    for (index, program) in PROGRAMS.iter().enumerate() {
        let mut catalog = cold_catalog();
        seen.later_block = vec![None; program.code.len()];
        // The memory behind each number of instructions.
        let mut memories = std::collections::BTreeMap::new();
        for instructions in 1..=2 * program.code.len() as u32 {
            for phase in 0..2 {
                let script = Script {
                    entry: program.code_va,
                    instructions,
                    patches: Vec::new(),
                    later: Vec::new(),
                    first_budget: None,
                    budgets: None,
                    live: None,
                    status: program.status,
                    registers,
                    backed: STORAGE,
                };
                let result = compare_resident(program, &mut catalog, &script, phase, &mut seen);
                if let (Reaches::Stores(_), Ok(machine)) = (&reaches, &result) {
                    memories
                        .entry(0)
                        .or_insert_with(|| memory(program, &script));
                    memories.insert(instructions, machine.storage.clone());
                }
                let label = || format!("{} cut at {instructions} phase {phase}", program.name);
                sort_out(result, label, &mut differences, &mut known);
            }
        }
        let missed = match &reaches {
            Reaches::Anything => None,
            Reaches::InLaterBlock(words) => {
                let word = words[index];
                (seen.later_block[word] != Some(word as u32)).then(|| {
                    format!("word {word} was not {word} instructions into a turn, in a later block")
                })
            }
            Reaches::Stores(pairs) => pairs[index].iter().find_map(|(name, words, bytes)| {
                let [before, after] = [words.start, words.end].map(|at| memories.get(&at));
                let (Some(before), Some(after)) = (before, after) else {
                    return Some(format!("{name} has no memory to compare"));
                };
                let changed = changed_bytes(before, after);
                let data = i64::from(DATA_VA & 0x1fff_ffff);
                let changed: Vec<_> = changed.map(|byte| i64::from(byte) - data).collect();
                (changed != bytes.clone().map(i64::from).collect::<Vec<_>>())
                    .then(|| format!("{name} changed bytes {changed:?}, not {bytes:?}"))
            }),
        };
        if let Some(missed) = missed {
            differences.0.push(format!("{}: {missed}", program.name));
        } else {
            reached += 1;
        }
    }
    println!(
        "turns {} native {} known {known:?}",
        seen.turns, seen.native
    );
    if !matches!(reaches, Reaches::Anything) {
        println!("reached {reached} of {}", PROGRAMS.len());
    }
    if !known.keys().all(|cause| expected.contains(cause)) {
        differences
            .0
            .push("a known difference that no program has".to_owned());
    }
    differences.finish();
}

/// The snippets and scripts of `run_forms`.
fn run_resident_forms(rounds: u64) {
    let mut differences = Differences::default();
    let mut known = std::collections::BTreeMap::new();
    for (index, program) in PROGRAMS.iter().enumerate() {
        let mut seen = Seen {
            words: vec![false; program.code.len()],
            ..Seen::default()
        };
        let mut catalog = cold_catalog();
        for entry in (0..program.code.len()).step_by(SNIPPET_WORDS) {
            for round in 0..rounds {
                let script = form_script(program, index, entry, round);
                let result = compare_resident(program, &mut catalog, &script, 0, &mut seen);
                let label = || {
                    let snippet = entry / SNIPPET_WORDS;
                    format!("{} snippet {snippet} round {round}", program.name)
                };
                sort_out(result, label, &mut differences, &mut known);
            }
        }
        print_seen(index, &seen.words);
    }
    println!("known {known:?}");
    differences.finish();
}
