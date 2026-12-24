// Compiled by `tests/native_turns.rs` behind `native_turns_harness.rs`.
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
    count_phase: u8,
}

/// What one lane left behind.
struct Left {
    /// After the exception the turn raised, if any, was entered.
    machine: Machine,
    retired: u32,
    stall: u32,
    blocks: u32,
    /// Or what the lane panicked with, which is where its machine stands.
    raw: Result<BlockExit, String>,
    exit: String,
    next: Option<u32>,
    devices: Vec<(char, u64, u32)>,
    /// Whether it asked for an interrupt window. A checkpoint serves the request,
    /// and does not tell where the budget ends too.
    window: Option<bool>,
}

impl Left {
    fn fault(&self) -> Option<CpuFault> {
        match self.raw {
            Ok(BlockExit::Fault(fault)) => Some(fault),
            _ => None,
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
}

use fn64_cpu_runtime::{execution::UnbackedFetchRegion, run_bank, CodeCatalog};

const ERET: u32 = 0x4200_0018;
const DEVICE: std::ops::Range<u64> = 0xffff_ffff_a400_0000..0xffff_ffff_a500_0000;

/// Every read has a side effect: the next one returns something else.
fn device_read(address: u64) -> Option<u32> {
    DEVICE.contains(&address).then(|| {
        DEVICES.with_borrow_mut(|log| {
            let value = 0x8000_1000 + address as u32 % 0x1000 + log.len() as u32;
            log.push(('r', address, value));
            value
        })
    })
}

fn device_write(address: u64, value: u32) -> bool {
    let device = DEVICE.contains(&address);
    if device {
        DEVICES.with_borrow_mut(|log| log.push(('w', address, value)));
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
        BlockExit::Fault(fault) => format!("fault {} {:?}", fault.at.pc, fault.kind),
        other => format!("{other:?}"),
    }
}

fn goes_on_at(exit: &BlockExit) -> Option<u32> {
    match exit {
        BlockExit::ImageChanged { at, .. } => Some(at.pc.get()),
        exit => next_pc(&BlockRun::new(*exit, 0)),
    }
}

impl Machine {
    /// Run `turn` from this state. Nothing of the other lane is left over.
    fn lane(
        mut self,
        turn: impl FnOnce(&mut RecompContext, &mut Rdram) -> (BlockExit, u32, u32, u32),
    ) -> Left {
        cpi::restore_icache_tags(&self.icache.as_slice().try_into().unwrap());
        take_mmio_stall_cycles();
        fn64_cpu_runtime::discard_executable_write_boundary();
        fn64_cpu_runtime::take_interrupt_window_boundary();
        DEVICES.with_borrow_mut(Vec::clear);
        let (count, compare) = (self.ctx.cop0_count, self.ctx.cop0_compare);
        self.ctx
            .synchronize_cop0_timing(count, self.count_phase, compare);
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            turn(&mut self.ctx, &mut Rdram::new(&mut self.storage))
        }));
        let window = Some(fn64_cpu_runtime::take_interrupt_window_boundary());
        self.icache = cpi::icache_tags().to_vec();
        let (raw, retired, stall, blocks) = match ran {
            Ok((exit, retired, stall, blocks)) => (Ok(exit), retired, stall, blocks),
            Err(payload) => {
                let text = payload.downcast_ref::<String>().cloned();
                let text =
                    text.unwrap_or_else(|| (*payload.downcast::<&str>().unwrap()).to_owned());
                (Err(text), 0, 0, 0)
            }
        };
        let mut exit = (raw.as_ref()).map_or_else(|panic| format!("panic: {panic}"), left_through);
        if let Ok(BlockExit::Fault(fault)) = raw {
            let vector = fault.enter_exception(&mut self.ctx);
            exit = format!("{exit} vector {vector:x?}");
        }
        Left {
            machine: self,
            retired,
            stall,
            blocks,
            next: raw.as_ref().ok().and_then(goes_on_at),
            raw,
            exit,
            devices: DEVICES.take(),
            window,
        }
    }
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
        ExecutionKey::new(BANK, GuestPc::new(pc))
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

    fn native(&self, shard: &Shard) -> Left {
        let left = self.machine.clone().lane(|ctx, mem| {
            let budget = InstructionBudget::new(self.budget).unwrap();
            let run = (shard.run)(self.key(self.pc), budget, ctx, mem);
            (run.exit, run.instructions, take_mmio_stall_cycles(), 1)
        });
        self.served(left, self.budget)
    }

    /// `left` with the request that its checkpoint served, given `limit`.
    fn served(&self, mut left: Left, limit: u32) -> Left {
        if let Ok(BlockExit::Checkpoint(_)) = left.raw {
            let pair = self.has_slot(self.pc + 4 * left.retired);
            let room = left.retired + 1 + u32::from(pair) <= limit;
            left.window = room.then_some(true);
        }
        left
    }

    /// Dynamic blocks as long as the code runs straight on, within the budget of
    /// the turn or up to `until`. Only the instructions before a block have
    /// passed for its Count reads, not their stalls: a native turn books those at
    /// its end. What a cut does to time is the subject of the ABI clock oracle
    /// (#1096).
    fn dynamic(&self, catalog: &mut DynamicMappedUnitCatalogV1, until: Option<u32>) -> Left {
        let limit = until.unwrap_or(self.budget);
        let phase = u32::from(self.machine.count_phase);
        let count = std::cell::Cell::new(self.machine.ctx.cop0_count);
        let window = std::cell::Cell::new(false);
        let mut left = self.machine.clone().lane(|ctx, mem| {
            let (mut pc, mut done, mut stall, mut blocks) = (self.pc, 0, 0, 0);
            loop {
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
                stall += take_mmio_stall_cycles();
                // Not a block: a pair that does not fit.
                let stayed = run.instructions == 0 && matches!(run.exit, BlockExit::Checkpoint(_));
                blocks += u32::from(!stayed);
                window.set(fn64_cpu_runtime::take_interrupt_window_boundary());
                // The base of Count was moved for this block, unless it wrote it.
                if let Some(written) = ctx.evidence_snapshot_v1().cop0_count_write {
                    count.set(written);
                }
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
                let elapsed = phase + done;
                ctx.synchronize_cop0_timing(
                    count.get().wrapping_add(elapsed / 2),
                    (elapsed % 2) as u8,
                    ctx.cop0_compare,
                );
            }
        });
        left.machine.ctx.cop0_count = count.get();
        left.window = Some(window.get());
        left
    }

    /// The instructions of the dynamic lane without its fetch, which is what
    /// refuses a turn outside kernel mode.
    fn unfetched(&self, until: Option<u32>) -> Left {
        let (start, words) = (GuestPc::new(self.program.code_va), self.program.code);
        let mut code = CodeCatalog::new();
        code.register(CodeBank::new(BANK, start, words.to_vec()).unwrap())
            .unwrap();
        let limit = until.unwrap_or(self.budget);
        let left = self.machine.clone().lane(|ctx, mem| {
            let budget = InstructionBudget::new(limit).unwrap();
            let run = run_bank(&code, BANK, self.key(self.pc), budget, ctx, mem);
            let run = run.unwrap_or_else(|op| {
                let before = self.retired_before(op.at.pc.get());
                BlockRun::new(BlockExit::Fault(op.into_cpu_fault()), before)
            });
            (run.exit, run.instructions, take_mmio_stall_cycles(), 1)
        });
        self.served(left, limit)
    }

    /// The state after the first `retired` instructions, which run straight on.
    fn after(&self, catalog: &mut DynamicMappedUnitCatalogV1, retired: u32) -> Left {
        if retired == 0 {
            let stay = BlockExit::Checkpoint(self.key(self.pc));
            return self.machine.clone().lane(|_, _| (stay, 0, 0, 1));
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

    /// How far the dynamic lane has to go for a turn that only native code ends
    /// there. It is an error if the reason does not hold.
    fn cut(&self, left: &Left, shard: &Shard) -> Result<Option<u32>, String> {
        let next = self.pc + 4 * left.retired;
        let holds = match left.raw {
            Ok(BlockExit::ImageChanged { at, miss }) => {
                let mut storage = left.machine.storage.clone();
                let mem = Rdram::new(&mut storage);
                let changed = |pc: u32| {
                    let (at, word) = (GuestPc::new(pc), self.word(pc));
                    fn64_cpu_runtime::verify_precompiled_instruction_word(BANK, at, word, &mem)
                        .err()
                };
                let runs_slot = self.has_slot(next) && !self.annuls_slot(next, &left.machine.ctx);
                let found = changed(next).or_else(|| changed(next + 4).filter(|_| runs_slot));
                at == self.key(next) && found == Some(miss)
            }
            Ok(BlockExit::Transfer(_) | BlockExit::ResolveTransfer { .. })
                if left.retired > 0
                    && left.next == Some(next)
                    && next == shard.end
                    && !self.ends_in_transfer(left.retired) =>
            {
                true
            }
            _ => return Ok(None),
        };
        if holds && left.retired <= self.budget {
            Ok(Some(left.retired))
        } else {
            Err(format!("no reason to stop: {}", left.brief()))
        }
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
    for (name, differs) in [
        ("devices", a.devices != b.devices),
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
    /// The resident lane panics at a transfer in a delay slot. The dynamic lane
    /// has a typed fault: unusable for a BC1 without COP1, else unsupported.
    /// The manual leaves a branch there undefined (16.3, p. 369).
    TransferInDelaySlot,
    /// ERET in a delay slot: the resident lane panics in front of it, the dynamic
    /// lane behind it, in code that should be unreachable.
    EretInDelaySlot,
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
    if start.machine.ctx.in_kernel_mode() {
        return known_instruction(start, catalog, native, dynamic, found);
    }
    // The dynamic lane raises the address error and does nothing else.
    let refusal = CpuFault::instruction_address_error(start.key(start.pc));
    let refused = (start.machine.clone()).lane(|_, _| (BlockExit::Fault(refusal), 1, 0, 1));
    if !compare_turn(dynamic, &refused, false).is_empty() {
        return None;
    }
    // The native lane does what the instructions do in that mode.
    let reference = start.unfetched(until);
    let mut ran = compare_turn(native, &reference, true);
    let instructions =
        ran.is_empty() || known_instruction(start, catalog, native, &reference, &ran).is_some();
    // It takes the time of the same instructions in kernel mode.
    let mut kernel = start.machine.clone();
    kernel.ctx.cop0_status |= 1 << 1;
    let kernel = Start {
        machine: &kernel,
        ..*start
    };
    ran.time.clear();
    if native.retired > 0 {
        let timed = kernel.dynamic(catalog, Some(native.retired));
        if timed.retired == native.retired {
            ran.compare_time(native, &timed);
        }
    }
    (instructions && ran.time.is_empty()).then_some(Known::UserMode)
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
        return known_panic(start, native, dynamic, panic)
            .or_else(|| eret_in_slot(start, native, dynamic, panic));
    }
    if !found.time.is_empty() {
        return None;
    }
    let only = |name: &str| found.machine.len() == 1 && found.machine.contains(name);
    let end = start.pc + 4 * native.retired;
    if native.retired > 0 && start.word(end - 4) >> 21 == 0x228 && native.fault().is_some() {
        return branch_without_cop1(start, catalog, native, dynamic, end - 4)
            .then_some(Known::Cop1BranchWithoutCop1);
    }
    let [a, b] = [native, dynamic].map(|left| left.machine.ctx.evidence_snapshot_v1());
    if only("random") {
        let steps = start.untaken_traps(catalog, native);
        let span = 32 - b.cop0_wired;
        let stepped = (b.cop0_random_phase + steps) % span;
        return (a.cop0_random_phase == stepped).then_some(Known::RandomAfterUntakenTrap);
    }
    if native.retired < 2 || !start.in_slot(end - 4) {
        return None;
    }
    let slot = start.word(end - 4);
    if slot & 0xffe0_ffff == 0x4000_4800 {
        let rt = (slot >> 16 & 31) as usize;
        let counted = (b.gprs[rt] as i32).wrapping_add(1) as i64 as u64;
        return (only(&format!("r{rt}")) && a.gprs[rt] == counted)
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

const fn unusable(unit: u8, epc: u32, branch_delay: bool) -> CpuFaultKind {
    CpuFaultKind::Exception {
        exception: CpuException::CoprocessorUnusable,
        epc: GuestPc::new(epc),
        branch_delay,
        instruction_code: 0,
        bad_vaddr: None,
        coprocessor: Some(unit),
    }
}

/// Whether the native lane did all in front of the BC1 at `pc` and then raised
/// COP1 unusable, and the dynamic lane ran the branch and its slot.
fn branch_without_cop1(
    start: &Start,
    catalog: &mut DynamicMappedUnitCatalogV1,
    native: &Left,
    dynamic: &Left,
    pc: u32,
) -> bool {
    // The dynamic lane does what its interpreter does with the same words.
    let interpreted = start.unfetched(Some(native.retired + 1));
    if !compare_turn(dynamic, &interpreted, true).is_empty() {
        return false;
    }
    let mut before = start.after(catalog, native.retired - 1);
    // See `RandomAfterUntakenTrap`.
    let steps = start.untaken_traps(catalog, native);
    before.machine.ctx.advance_cop0_random(steps);
    let ctx = &before.machine.ctx;
    let usable = ctx.cop0_status & 1 << 29 != 0;
    let word = start.word(pc);
    let to = if taken(word, ctx) {
        (pc + 4).wrapping_add((word as i16 as u32) << 2)
    } else {
        pc + 8
    };
    let faulted_in_slot = dynamic.fault().is_some_and(|fault| {
        let epc = GuestPc::new(pc);
        fault.at.pc.get() == pc + 4
            && matches!(fault.kind, CpuFaultKind::Exception { epc: at, branch_delay: true, .. } if at == epc)
    });
    let went_on =
        dynamic.retired == native.retired + 1 && (dynamic.next == Some(to) || faulted_in_slot);
    let fault = CpuFault {
        at: start.key(pc),
        kind: unusable(1, pc, false),
    };
    let (retired, devices) = (native.retired, before.devices);
    let mut raised = (before.machine).lane(|_, _| (BlockExit::Fault(fault), retired, 0, 1));
    raised.devices = devices;
    !usable && went_on && compare_turn(native, &raised, true).is_empty()
}

/// What the resident lane says of a transfer in the delay slot at `pc`.
fn transfer_in_slot(pc: u32) -> String {
    format!(
        "control transfer at {pc:#010X} has no admitted delay slot or is architecturally \
         UNPREDICTABLE in a delay slot"
    )
}

/// Whether both lanes panicked at ERET in a delay slot, the dynamic one after it.
fn eret_in_slot(start: &Start, native: &Left, dynamic: &Left, panic: &str) -> Option<Known> {
    let behind = "internal error: entered unreachable code: a delay-slot instruction is never \
                  itself a control transfer";
    let end = start.pc + 4 * start.program.code.len() as u32;
    let slot = (start.pc + 4..end)
        .step_by(4)
        .find(|&pc| start.has_slot(pc - 4))?;
    let mut returned = native.machine.clone();
    returned.ctx.exception_return_pc();
    returned.ctx.advance_cop0_random(1);
    let mut returned = returned.lane(|_, _| (BlockExit::ThreadReturn, 0, 0, 1));
    returned.devices.clone_from(&native.devices);
    (start.word(slot) == ERET
        && panic == transfer_in_slot(slot)
        && dynamic.raw == Err(behind.to_owned())
        && state_that_differs(&returned, dynamic).is_empty())
    .then_some(Known::EretInDelaySlot)
}

/// The native lane panicked. Until then it did what the dynamic lane did, which
/// has a typed fault for the same instruction.
fn known_panic(start: &Start, native: &Left, dynamic: &Left, panic: &str) -> Option<Known> {
    let fault = dynamic.fault()?;
    let pc = fault.at.pc.get();
    let word = start.word(pc);
    let mut entered = native.machine.clone();
    fault.enter_exception(&mut entered.ctx);
    let mut entered = entered.lane(|_, _| (BlockExit::ThreadReturn, 0, 0, 1));
    entered.devices.clone_from(&native.devices);
    if !state_that_differs(&entered, dynamic).is_empty() {
        return None;
    }
    let before = start.retired_before(pc);
    let in_slot = start.in_slot(pc)
        && fn64_cpu_runtime::decode(word).is_prohibited_in_delay_slot()
        && panic == transfer_in_slot(pc);
    match fault.kind {
        CpuFaultKind::UnsupportedInstruction { word: named }
            if named == word && dynamic.retired == before =>
        {
            if in_slot {
                Some(Known::TransferInDelaySlot)
            } else {
                (unsupported(word).as_deref() == Some(panic)).then_some(Known::Unsupported)
            }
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
        kind => {
            let ctx = &native.machine.ctx;
            let (unit, usable) = if fn64_cpu_runtime::decode(word).requires_cop0() {
                (0, ctx.cop0_usable())
            } else {
                (1, word >> 21 != 0x228 || ctx.cop0_status & 1 << 29 != 0)
            };
            (in_slot
                && !usable
                && kind == unusable(unit, pc - 4, true)
                && dynamic.retired == before + 2)
                .then_some(Known::TransferInDelaySlot)
        }
    }
}

/// What the resident lane says of an instruction that neither lane models.
fn unsupported(word: u32) -> Option<String> {
    let reg = word >> 11 & 31;
    Some(match (word >> 26, word >> 21 & 31) {
        (0x10, 0) => format!("unsupported mfc0 from COP0 register {reg}"),
        (0x10, 1) => format!("unsupported dmfc0 from COP0 register {reg}"),
        (0x10, 4) => format!("unsupported mtc0 to COP0 register {reg}"),
        (0x10, 5) => format!("unsupported dmtc0 to COP0 register {reg}"),
        (0x12 | 0x32 | 0x36 | 0x3a | 0x3e, _) => {
            "COP2 access in recompiled code: COP2 is unused on the N64 and not modeled".to_owned()
        }
        _ => return None,
    })
}

/// Where the runtime has no model, whichever lane calls it.
fn neither_lane_models(panic: &str) -> bool {
    [
        "FR=0 doubleword ",
        "COP0 Wired value ",
        "TLBP found multiple matching entries;",
    ]
    .iter()
    .any(|cause| panic.starts_with(cause))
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
    words: Vec<bool>,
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
        count_phase,
    };
    let code_end = program.code_va + 4 * program.code.len() as u32;
    let mut budgets = script.budgets.map(Rng);
    let (mut turn, mut done, mut pc) = (0, 0, script.entry);
    while done < script.instructions && (program.code_va..code_end).contains(&pc) {
        for &(_, at, word) in script.later.iter().filter(|(when, ..)| *when == turn) {
            Rdram::new(&mut machine.storage).store_w(direct(at), word);
        }
        // As the live clock does before each slice.
        machine.ctx.take_cop0_timing_writes();
        let tight = budgets
            .as_mut()
            .and_then(|rng| (rng.below(4) == 0).then(|| 1 + rng.below(90)));
        let limit = script.instructions - done;
        let start = Start {
            program,
            machine: &machine,
            pc,
            budget: tight.unwrap_or(4096).min(limit).max(2),
        };
        let at = format!("turn {turn} at {pc:#x} budget {}", start.budget);
        let stop = |reason: String| {
            let mut found = TurnDifference::default();
            found.machine.insert("stop".to_owned());
            (format!("{at}: {reason}"), found)
        };
        let shard = (program.shards.iter()).find(|shard| (shard.start..shard.end).contains(&pc));
        let mut native = shard.map(|shard| start.native(shard));
        let mut until = None;
        if let (Some(shard), Some(left)) = (shard, &native) {
            until = start.cut(left, shard).map_err(&stop)?;
        }
        if until == Some(0) {
            // The dynamic lane takes the entry, from the same state.
            let left = native.take().unwrap();
            let touched = compare_turn(&left, &start.after(catalog, 0), false);
            if !touched.is_empty() {
                let (machine, time) = (&touched.machine, &touched.time);
                let report = format!("{at}: refused, but left machine {machine:?} time {time:?}");
                return Err((report, touched));
            }
        }
        let left = match native {
            Some(native) => {
                let dynamic = start.dynamic(catalog, until);
                let first = (pc - program.code_va) as usize / 4;
                let end = (first + native.retired as usize).min(program.code.len());
                // Resident code leaves the I-cache model alone at CACHE (#1096).
                let words = &program.code[first..end];
                let cache_op = words.iter().any(|word| word >> 26 == 0x2f);
                let mut found = compare_turn(&native, &dynamic, cache_op);
                if !found.is_empty() {
                    found.known = known(&start, catalog, &native, &dynamic, &found, until);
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
                }
                native
            }
            None => start.dynamic(catalog, None),
        };
        if let Err(panic) = &left.raw {
            if neither_lane_models(panic) {
                break;
            }
            return Err(stop(left.exit));
        }
        seen.turns += 1;
        turn += 1;
        done += left.retired;
        machine = left.machine;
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
    cpi::reset_icache();
    fn64_cpu_runtime::set_mmio_hooks(Some(device_read), Some(device_write));
    DynamicMappedUnitCatalogV1::new([0x5A; 32]).unwrap()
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

/// The programs and scripts of `run_generated`.
fn run_resident_generated(rounds: u64) {
    let mut differences = Differences::default();
    let mut known = std::collections::BTreeMap::new();
    let mut seen = Seen::default();
    for (index, program) in PROGRAMS.iter().enumerate() {
        let mut catalog = cold_catalog();
        for round in 0..rounds {
            let mut rng = generated_rng(index, round);
            let script = generated_script(program, &mut rng);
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
    println!("known {known:?}");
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
