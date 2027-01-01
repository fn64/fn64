// Compiled by `tests/native_turns.rs` with the emitted shards and the `PROGRAMS`
// table behind it. Runs each program in both lanes and compares every turn.

use fn64_cpu_runtime::{
    BackedPrecompiledGenerationCatalogV1, BankId, BlockExit, BlockProgram, BlockRun,
    CatalogBlockProgramV1, CodeBank, CpuException, CpuFault, CpuFaultKind, DynamicMappedErrorV1,
    DynamicMappedUnitCatalogV1, ExecutionKey, GeneratedBankRunner, GuestPc, HostFunctionCatalogV1,
    InstructionBudget, NoLateHostBindings, PrecompiledGenerationCatalog, ProgramArtifactIdentity,
    Rdram, RecompContext, RecompContextEvidenceSnapshotV1, cpi, mmio_stall_cycles,
    take_mmio_stall_cycles,
};

type Runner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;

struct Shard {
    start: u32,
    end: u32,
    run: Runner,
}

struct Program {
    name: &'static str,
    bank: BankId,
    /// Live code from `code_va` on. The shards cover part of it.
    code_va: u32,
    code: &'static [u32],
    shards: &'static [Shard],
    /// Where proven code starts, if it does: the dynamic lane ends a block there.
    proven_va: Option<u32>,
    /// CP0 Status.
    status: u32,
}

/// One fixed scenario: words to patch before entry and the expected end.
struct Case {
    program: usize,
    name: &'static str,
    entry: u32,
    instructions: u32,
    patches: &'static [(u32, u32)],
    stall: u32,
    t1: u32,
    native_turns: u32,
    status: u32,
    /// `(turn, address, word)`: another writer, between two turns.
    later: &'static [(usize, u32, u32)],
    /// The most that the first turn is offered. Resident turns only.
    first_budget: Option<u32>,
    /// Bytes of RDRAM that exist.
    backed: usize,
}

impl Case {
    fn script(&self) -> Script {
        Script {
            entry: self.entry,
            instructions: self.instructions,
            patches: self.patches.to_vec(),
            later: self.later.to_vec(),
            first_budget: self.first_budget,
            budgets: None,
            live: None,
            status: self.status,
            registers: Registers::Plain,
            backed: self.backed,
        }
    }
}

const DATA_VA: u32 = 0x8000_6000;
/// Of the programs `run_forms` runs. Matches `native_turns.rs`.
const SNIPPET_WORDS: usize = 6;
const STORAGE: usize = 0x8000;
const DEVICE: std::ops::Range<u64> = 0xffff_ffff_a400_0000..0xffff_ffff_a500_0000;
const BANK: BankId = BankId::new(1);

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }
    fn below(&mut self, bound: u32) -> u32 {
        self.next() % bound
    }
}

/// What a lane did in one turn, without which lane it was.
#[derive(Clone, Debug, PartialEq)]
struct Turn {
    pc: u32,
    retired: u32,
    stall: u32,
    exit: String,
    /// In front of the exception that the turn raised, if any: entering it would
    /// overwrite what a lane did to EPC and Cause.
    registers: RecompContextEvidenceSnapshotV1,
    icache: Vec<u32>,
    dcache: Vec<u32>,
}

struct Outcome {
    turns: Vec<Turn>,
    storage: Vec<u8>,
}

/// What one lane keeps from run to run: its dynamic blocks and both caches.
struct Lane {
    catalog: DynamicMappedUnitCatalogV1,
    icache: Vec<u32>,
    dcache: Vec<u32>,
}

impl Lane {
    fn cold() -> Self {
        cpi::reset_caches();
        Self {
            catalog: DynamicMappedUnitCatalogV1::new([0x5A; 32]).unwrap(),
            icache: cpi::icache_tags().to_vec(),
            dcache: cpi::dcache_tags().to_vec(),
        }
    }
}

/// The dynamic lane alone, and the native one with its fallback.
struct Lanes {
    dynamic: Lane,
    native: Lane,
}

impl Lanes {
    fn cold() -> Self {
        Self {
            dynamic: Lane::cold(),
            native: Lane::cold(),
        }
    }
}

/// What the registers hold at the start.
#[derive(Clone, Copy)]
enum Registers {
    Plain,
    /// Unusual values, drawn from this seed.
    Unusual(u64),
    /// No byte of t0 to t7, or of eight neighbouring FPRs, occurs twice among them
    /// or in the first words of data.
    DistinctBytes,
}

/// Everything outside the machine that shapes one run.
struct Script {
    entry: u32,
    instructions: u32,
    patches: Vec<(u32, u32)>,
    /// `(turn, address, word)`: another writer, between two turns.
    later: Vec<(usize, u32, u32)>,
    /// The most that the first turn is offered. Resident turns only.
    first_budget: Option<u32>,
    /// Seeds the budget of each turn. `None` offers plenty.
    budgets: Option<u64>,
    /// Seeds what each turn finds in a running game: stalls that are still open,
    /// and devices that cost time and answer only once. Resident turns only.
    live: Option<u64>,
    status: u32,
    registers: Registers,
    /// Bytes of RDRAM that exist.
    backed: usize,
}

fn direct(va: u32) -> u64 {
    0xffff_ffff_0000_0000 | u64::from(va)
}

/// Integers and floats at the edges of what an instruction accepts.
const VALUES: [u64; 20] = [
    0,
    1,
    7,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_8000_0000,
    0x0000_0000_7fff_ffff,
    0x8000_0000_0000_0000,
    0x7fff_ffff_ffff_ffff,
    0x0000_0001_0000_0000,
    0x0123_4567_89ab_cdef,
    0x3f80_0000_4000_0000, // 1.0 and 2.0
    0x3ff8_0000_0000_0000, // 1.5
    0xc12e_8480_0000_0000, // -1000000.0
    0x7f80_0000_ff80_0000, // infinities
    0x7ff0_0000_0000_0000,
    0x7fc0_0000_7fa0_0000, // NaNs
    0x7ff4_0000_0000_0000,
    0x0000_0001_0040_0000, // denormals
    0x000f_ffff_ffff_ffff,
    0x4f00_0000_5f00_0000, // 2^31 and 2^63
];

fn context(program: &Program, script: &Script) -> RecompContext {
    let mut ctx = RecompContext::new();
    ctx.cop0_status = script.status;
    for reg in 1..32 {
        ctx.set_r(reg, u64::from(reg as u32 * 0x0101));
    }
    let distinct = matches!(script.registers, Registers::DistinctBytes);
    let bytes_from = |first: u8| u64::from_be_bytes(std::array::from_fn(|at| first + at as u8));
    let mut unusual = match script.registers {
        Registers::Unusual(seed) => Some(Rng(seed)),
        Registers::Plain | Registers::DistinctBytes => None,
    };
    if distinct {
        for reg in 0..8 {
            ctx.set_r(8 + reg, bytes_from(0x40 + 8 * reg as u8));
        }
    }
    if let Some(rng) = &mut unusual {
        for reg in 1..16 {
            ctx.set_r(reg, VALUES[rng.below(20) as usize]);
        }
    }
    ctx.set_r(29, direct(DATA_VA));
    // Code pointers, for stores into code and for register jumps.
    ctx.set_r(16, direct(program.code_va));
    ctx.set_r(
        17,
        direct(program.code_va + 4 * (program.code.len() as u32 / 2)),
    );
    ctx.set_r(31, direct(program.code_va + 8));
    if script.live.is_some() {
        ctx.set_r(28, DEVICE.start);
    }
    // Instructions to store: `addiu t1, t1, 5` and `lw t0, 0(sp)`.
    ctx.set_r(18, 0x2529_0005);
    ctx.set_r(19, 0xffff_ffff_8fa8_0000);
    let mut snapshot = ctx.evidence_snapshot_v1();
    for (reg, fgr) in snapshot.physical_fgrs.iter_mut().enumerate() {
        // A different float in each half of each physical register.
        let low = 0x3f80_0000 + ((reg as u64) << 20);
        *fgr = (low + 0x0008_0000) << 32 | low;
        if distinct {
            *fgr = bytes_from(0xC0 + 8 * (reg % 8) as u8);
        }
    }
    if let Some(rng) = &mut unusual {
        for fgr in &mut snapshot.physical_fgrs {
            if rng.below(2) == 0 {
                *fgr = VALUES[rng.below(20) as usize];
            }
        }
        snapshot.hi = VALUES[rng.below(20) as usize];
        snapshot.lo = VALUES[rng.below(20) as usize];
        snapshot.fpu_cond = rng.below(2) == 0;
        // A rounding mode, and now and then an enabled exception.
        snapshot.fcsr = rng.below(4) | u32::from(rng.below(4) == 0) << (7 + rng.below(5));
        if rng.below(2) == 0 {
            snapshot.fcsr |= 1 << 24;
        }
        snapshot.cop0_epc = rng.next().into();
        snapshot.cop0_badvaddr = u64::from(rng.next());
        snapshot.cop0_entry_hi = u64::from(rng.next()) & 0xe0ff;
    }
    ctx.restore_evidence_snapshot_v1(&snapshot);
    ctx
}

fn next_pc(run: &BlockRun) -> Option<u32> {
    match run.exit {
        BlockExit::Transfer(key) | BlockExit::Checkpoint(key) | BlockExit::Yield(key) => {
            Some(key.pc.get())
        }
        BlockExit::ResolveTransfer { target_pc, .. } | BlockExit::ResolveCall { target_pc, .. } => {
            Some(target_pc.get())
        }
        _ => None,
    }
}

fn exit_name(run: &BlockRun, budget: InstructionBudget) -> String {
    let spent = run.instructions >= budget.get();
    match run.exit {
        // The live loop checkpoints a transfer that spent the budget.
        BlockExit::Transfer(key) if spent => format!("checkpoint {}", key.pc),
        BlockExit::ResolveTransfer { target_pc, .. } if spent => format!("checkpoint {target_pc}"),
        // A lane proves only a target inside its own words. The live loop
        // resolves both kinds the same way.
        BlockExit::Transfer(key) => format!("to {}", key.pc),
        BlockExit::ResolveTransfer { target_pc, .. } => format!("to {target_pc}"),
        BlockExit::Checkpoint(key) => format!("checkpoint {}", key.pc),
        BlockExit::Yield(key) => format!("yield {}", key.pc),
        BlockExit::ResolveCall {
            target_pc, resume, ..
        } => format!("call {target_pc} {}", resume.pc),
        // The registers have the address.
        BlockExit::WideTransfer { .. } => "to wide code".to_owned(),
        BlockExit::Fault(fault) => format!("fault {} {:?}", fault.at.pc, fault.kind),
        other => format!("{other:?}"),
    }
}

/// The code, its data and the patches that come before entry.
fn memory(program: &Program, script: &Script) -> Vec<u8> {
    let mut storage = vec![0u8; STORAGE];
    let mut mem = Rdram::new(&mut storage);
    for (index, &word) in program.code.iter().enumerate() {
        mem.store_w(direct(program.code_va + 4 * index as u32), word);
    }
    for index in 0..64 {
        // Small floats, which are also harmless integers.
        mem.store_w(direct(DATA_VA + 4 * index), 0x3f80_0000 + (index << 19));
    }
    mem.store_w(direct(DATA_VA), 7);
    for &(at, word) in &script.patches {
        mem.store_w(direct(at), word);
    }
    storage.truncate(script.backed);
    storage
}

/// Run `script`, natively where `shards` allows. Returns the native turns too.
/// `seen` marks the words that ran natively.
fn run(
    program: &Program,
    lane: &mut Lane,
    script: &Script,
    shards: &[Shard],
    mut seen: Option<&mut [bool]>,
) -> (Outcome, u32) {
    let mut storage = memory(program, script);
    let code_end = program.code_va + 4 * program.code.len() as u32;
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = context(program, script);
    cpi::restore_icache_tags(&lane.icache.as_slice().try_into().unwrap());
    cpi::restore_dcache_tags(&lane.dcache.as_slice().try_into().unwrap());
    take_mmio_stall_cycles();
    fn64_cpu_runtime::discard_executable_write_boundary();
    let mut budgets = script.budgets.map(Rng);
    let (mut turns, mut native_turns, mut done, mut pc) = (Vec::new(), 0, 0, script.entry);
    while done < script.instructions && (program.code_va..code_end).contains(&pc) {
        for &(_, at, word) in script
            .later
            .iter()
            .filter(|(turn, ..)| *turn == turns.len())
        {
            mem.store_w(direct(at), word);
        }
        let limit = script.instructions - done;
        let tight = budgets
            .as_mut()
            .and_then(|rng| (rng.below(4) == 0).then(|| 1 + rng.below(9)));
        let offered = tight.unwrap_or(4096);
        // A pair needs room for two, as the live runner guarantees.
        let budget = InstructionBudget::new(offered.min(limit).max(2)).unwrap();
        let key = ExecutionKey::new(program.bank, GuestPc::new(pc));
        let shard = shards
            .iter()
            .find(|shard| (shard.start..shard.end).contains(&pc));
        // COP0 Random is one of the registers.
        let cost = |ctx: &RecompContext| {
            (
                mmio_stall_cycles(),
                cpi::icache_tags().to_vec(),
                ctx.evidence_snapshot_v1(),
            )
        };
        let before = shard.map(|_| cost(&ctx));
        let native = shard.map(|shard| (shard.run)(key, budget, &mut ctx, &mut mem));
        let run = match native {
            Some(BlockRun {
                exit: BlockExit::ImageChanged { at, .. },
                instructions,
                ..
            })
            | Some(BlockRun {
                exit:
                    BlockExit::Fault(CpuFault {
                        at,
                        kind: CpuFaultKind::MissingAotEntry,
                    }),
                instructions,
                ..
            }) => {
                assert_eq!(
                    (at, instructions),
                    (key, 0),
                    "a refused turn retires nothing"
                );
                assert!(
                    before == Some(cost(&ctx)),
                    "a refused turn at {pc:#x} charges nothing"
                );
                None
            }
            native => native,
        };
        let ran_natively = run.is_some();
        native_turns += u32::from(ran_natively);
        let run = run.unwrap_or_else(|| {
            let block = lane.catalog.activate_and_run_basic_block_view(
                key,
                budget,
                &mut ctx,
                &mut mem,
                |va| Some(va.to_guest_pc().get()) == program.proven_va,
                |_| false,
            );
            match block {
                Ok(block) => block.run,
                // Outside kernel mode the fetch raises an address error.
                Err(DynamicMappedErrorV1::Fetch {
                    fault,
                    attempted_instructions,
                }) => BlockRun {
                    exit: BlockExit::Fault(fault),
                    instructions: attempted_instructions,
                },
                Err(error) => panic!("the dynamic lane admits the block: {error:?}"),
            }
        });
        done += run.instructions;
        let registers = ctx.evidence_snapshot_v1();
        if let BlockExit::Fault(fault) = run.exit {
            fault.enter_exception(&mut ctx);
        }
        if let Some(seen) = seen.as_deref_mut().filter(|_| ran_natively) {
            let first = (pc - program.code_va) / 4;
            // An instruction that faults is attempted, and counts.
            for word in first..(first + run.instructions).min(program.code.len() as u32) {
                seen[word as usize] = true;
            }
        }
        turns.push(Turn {
            pc,
            retired: run.instructions,
            stall: take_mmio_stall_cycles(),
            exit: exit_name(&run, budget),
            registers,
            icache: cpi::icache_tags().to_vec(),
            dcache: cpi::dcache_tags().to_vec(),
        });
        // A live runner charges Count between slices.
        ctx.cop0_count = ctx.cop0_count.wrapping_add(run.instructions);
        match next_pc(&run) {
            Some(next) => pc = next,
            None => break,
        }
    }
    drop(mem);
    lane.icache = cpi::icache_tags().to_vec();
    lane.dcache = cpi::dcache_tags().to_vec();
    (Outcome { turns, storage }, native_turns)
}

/// The dynamic run, and how many native turns matched it. `Err` describes the
/// first difference, which must not carry over into the next run.
fn compare(
    program: &Program,
    lanes: &mut Lanes,
    script: &Script,
    label: &str,
    seen: Option<&mut [bool]>,
) -> Result<(Outcome, u32), String> {
    let result = compare_in(program, lanes, script, label, seen);
    if result.is_err() {
        *lanes = Lanes::cold();
    }
    result
}

fn compare_in(
    program: &Program,
    lanes: &mut Lanes,
    script: &Script,
    label: &str,
    seen: Option<&mut [bool]>,
) -> Result<(Outcome, u32), String> {
    let at = format!("{} {label} status {:#x}", program.name, script.status);
    let dynamic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(program, &mut lanes.dynamic, script, &[], None)
    }));
    let native = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(program, &mut lanes.native, script, program.shards, seen)
    }));
    let ((dynamic, _), (native, native_turns)) = match (dynamic, native) {
        (Ok(dynamic), Ok(native)) => (dynamic, native),
        (Err(_), Err(_)) => return Err(BOTH_PANICKED.into()),
        (Ok(_), Err(_)) => return Err(format!("{at}: only the native lane panicked")),
        (Err(_), Ok(_)) => return Err(format!("{at}: only the dynamic lane panicked")),
    };
    for turn in 0..dynamic.turns.len().max(native.turns.len()) {
        let (Some(a), Some(b)) = (dynamic.turns.get(turn), native.turns.get(turn)) else {
            return Err(format!("{at}: turn {turn} ran in one lane only"));
        };
        if a == b {
            continue;
        }
        let brief = |t: &Turn| {
            let Turn {
                pc,
                retired,
                stall,
                exit,
                ..
            } = t;
            format!("pc {pc:#x} retired {retired} stall {stall} exit {exit}")
        };
        let lines = |turn: &Turn| {
            let registers = &turn.registers;
            format!("{registers:#x?}")
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let registers: Vec<_> = (lines(a).into_iter().zip(lines(b)).enumerate())
            .filter(|(_, (a, b))| a != b)
            .map(|(line, (a, b))| format!("line {line}: {} / {}", a.trim(), b.trim()))
            .take(6)
            .collect();
        return Err(format!(
            "{at}: turn {turn}\n  dynamic {}\n  native  {}\n  registers {registers:?} icache {}",
            brief(a),
            brief(b),
            if a.icache == b.icache {
                "equal"
            } else {
                "differs"
            }
        ));
    }
    if dynamic.storage != native.storage {
        return Err(format!("{at}: memory differs"));
    }
    Ok((dynamic, native_turns))
}

thread_local! {
    static RUNNER_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static CHAINED_SHARDS: std::cell::Cell<&'static [Shard]> = const { std::cell::Cell::new(&[]) };
}

fn run_chained_shard(
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram,
) -> BlockRun {
    let pc = entry.pc.get();
    RUNNER_CALLS.set(RUNNER_CALLS.get() + 1);
    let shard = (CHAINED_SHARDS.get().iter()).find(|shard| (shard.start..shard.end).contains(&pc));
    (shard.expect("the compiled part has no holes").run)(entry, budget, ctx, mem)
}

/// The two instances of the live block dispatcher.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Dispatcher {
    Plain,
    NativeImages,
    /// With a request for a lookup left over at the start of every dispatch.
    NativeImagesAfterRequest,
}

/// The compiled part of one program under a dispatcher that links its turns.
struct Chained {
    program: CatalogBlockProgramV1,
    compiled: std::ops::Range<u32>,
}

impl Chained {
    fn new(program: &'static Program) -> Self {
        Self::with_history(program, false)
    }

    fn with_history(program: &'static Program, enabled: bool) -> Self {
        let (first, last) = (&program.shards[0], program.shards.last().unwrap());
        let compiled = first.start..last.end;
        let word = |va: u32| (va - program.code_va) as usize / 4;
        let words = program.code[word(compiled.start)..word(compiled.end)].to_vec();
        let start = GuestPc::new(compiled.start);
        let mut blocks = BlockProgram::new();
        blocks.set_execution_destination_history_enabled(enabled);
        blocks
            .register(
                CodeBank::new(BANK, start, words).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    BANK,
                    run_chained_shard,
                    ProgramArtifactIdentity::new([1; 32]),
                ),
            )
            .unwrap();
        let entry = ExecutionKey::new(BANK, start);
        let budget = InstructionBudget::new(4096).unwrap();
        CHAINED_SHARDS.set(program.shards);
        Self {
            program: CatalogBlockProgramV1::new(blocks, entry, budget).unwrap(),
            compiled,
        }
    }

    /// Everything the machine shows where the chain stops, and its block count.
    fn run(&self, program: &Program, script: &Script, dispatcher: Dispatcher) -> (String, u32) {
        let generations = std::cell::RefCell::new(
            BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), vec![])
                .unwrap(),
        );
        let hosts = HostFunctionCatalogV1::new(vec![]).unwrap();
        let mut storage = memory(program, script);
        let mut mem = Rdram::new(&mut storage);
        let mut ctx = context(program, script);
        cpi::reset_caches();
        take_mmio_stall_cycles();
        fn64_cpu_runtime::discard_executable_write_boundary();
        fn64_cpu_runtime::take_native_image_lookup();
        let dispatch = match dispatcher {
            Dispatcher::Plain => {
                CatalogBlockProgramV1::dispatch_exposing_exceptions_with_generation_cell_at_budget
            }
            _ => CatalogBlockProgramV1::dispatch_native_images_at_budget,
        };
        let (mut done, mut blocks, mut pc) = (0, 0, script.entry);
        let stop = loop {
            let left = script
                .instructions
                .saturating_sub(done + fn64_cpu_runtime::mmio_stall_cycles());
            if left == 0 || !self.compiled.contains(&pc) {
                break format!("at {pc:#x}");
            }
            if dispatcher == Dispatcher::NativeImagesAfterRequest {
                fn64_cpu_runtime::request_native_image_lookup();
            }
            let run = fn64_cpu_runtime::with_mmio_turn(done, || {
                dispatch(
                    &self.program,
                    ExecutionKey::new(BANK, GuestPc::new(pc)),
                    &hosts,
                    &NoLateHostBindings,
                    &generations,
                    InstructionBudget::new(left).unwrap(),
                    &mut ctx,
                    &mut mem,
                )
            })
            .unwrap();
            done += run.instructions;
            blocks += run.blocks;
            match run.exit {
                BlockExit::Transfer(key) | BlockExit::Checkpoint(key) if run.instructions > 0 => {
                    pc = key.pc.get();
                }
                BlockExit::ResolveTransfer { target_pc, .. } => pc = target_pc.get(),
                BlockExit::ResolveCall { target_pc, .. } => pc = target_pc.get(),
                // A target outside the compiled part, however it is reported.
                BlockExit::Fault(CpuFault {
                    at,
                    kind: CpuFaultKind::UnmappedPc { .. },
                }) => break format!("at {:#x}", at.pc.get()),
                exit => break format!("{exit:?}"),
            }
        };
        drop(mem);
        let state = format!(
            "{stop} retired {done} blocks {blocks} stall {} {:?} {:?} {:?} {storage:?}",
            take_mmio_stall_cycles(),
            cpi::dcache_tags(),
            ctx.evidence_snapshot_v1(),
            cpi::icache_tags()
        );
        (state, blocks)
    }

    /// How many turns each dispatcher linked, if they agree.
    fn compare(&self, program: &Program, script: &Script, label: &str) -> Result<u32, String> {
        let run = |dispatcher| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.run(program, script, dispatcher)
            }))
            .ok()
        };
        let plain = run(Dispatcher::Plain);
        for other in [
            Dispatcher::NativeImages,
            Dispatcher::NativeImagesAfterRequest,
        ] {
            if run(other) != plain {
                return Err(format!(
                    "{} {label}: {other:?} differs from the plain dispatcher",
                    program.name
                ));
            }
        }
        plain.map(|(_, blocks)| blocks).ok_or(BOTH_PANICKED.into())
    }
}

const BOTH_PANICKED: &str = "both lanes panicked";

/// Differences found so far. Every one is reported, not only the first.
#[derive(Default)]
struct Differences(Vec<String>);

impl Differences {
    fn check<T>(&mut self, result: Result<T, String>) -> Option<T> {
        match result {
            Ok(value) => return Some(value),
            Err(difference) if difference == BOTH_PANICKED => {}
            Err(difference) => self.0.push(difference),
        }
        None
    }

    fn finish(self) {
        let count = self.0.len();
        for difference in self.0.iter().take(12) {
            eprintln!("{difference}");
        }
        assert_eq!(count, 0, "differences between the lanes");
    }
}

fn run_cases(cases: &[Case]) {
    let mut differences = Differences::default();
    for case in cases {
        let program = &PROGRAMS[case.program];
        let script = case.script();
        let result = compare(program, &mut Lanes::cold(), &script, case.name, None);
        let Some((dynamic, native_turns)) = differences.check(result) else {
            continue;
        };
        let stall: u32 = dynamic.turns.iter().map(|turn| turn.stall).sum();
        let t1 = dynamic.turns.last().unwrap().registers.gprs[9] as u32;
        if (stall, t1, native_turns) != (case.stall, case.t1, case.native_turns) {
            differences.0.push(format!(
                "{}: (stall, t1, native turns) is {:?}, expected {:?}",
                case.name,
                (stall, t1, native_turns),
                (case.stall, case.t1, case.native_turns)
            ));
        }
    }
    differences.finish();
}

/// Words worth patching in: straight code, a load, its use, transfers, a trap.
const PATCHES: [u32; 10] = [
    0,
    0x2529_0005,
    0x8fa8_0000,
    0x0108_4821,
    0x1000_0003,
    0x03e0_0008,
    0xafa9_0010,
    0x4000_4800,
    0x4500_0002, // bc1f
    0x0000_000c, // syscall
];

fn status(rng: &mut Rng, usual: u32) -> u32 {
    match rng.below(8) {
        0 => usual & !(1 << 29),                 // CU1 clear
        1 => usual | 1 << 30,                    // CU2 set
        2 => usual | 2,                          // EXL set
        3 => usual | 1 << 3 | rng.below(2) << 1, // Supervisor mode, or not with EXL set
        _ => usual,
    }
}

fn generated_rng(index: usize, round: u64) -> Rng {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (index as u64) << 32 ^ (round + 1));
    for _ in 0..4 {
        rng.next();
    }
    rng
}

fn generated_script(program: &Program, rng: &mut Rng) -> Script {
    let words = program.code.len() as u32;
    // Often the start, where some programs loop back to.
    let entry = match rng.below(3) {
        0 => 0,
        _ => rng.below(words),
    };
    // Anywhere, or where a block of the longest length ends.
    let place = |rng: &mut Rng| match rng.below(2) {
        0 => (entry + 61 + rng.below(5)) % words,
        _ => rng.below(words),
    };
    let word = |rng: &mut Rng| PATCHES[rng.below(PATCHES.len() as u32) as usize];
    let mut patches = Vec::new();
    let mut later = Vec::new();
    for _ in 0..rng.below(4) {
        let at = place(rng);
        patches.push((program.code_va + 4 * at, word(rng)));
        // Often the compiled word comes back, with the block that ran
        // without it still cached.
        if rng.below(2) == 0 {
            let turn = 1 + rng.below(6) as usize;
            later.push((turn, program.code_va + 4 * at, program.code[at as usize]));
        }
    }
    for _ in 0..rng.below(3) {
        let at = place(rng);
        later.push((
            rng.below(12) as usize,
            program.code_va + 4 * at,
            word(rng),
        ));
    }
    Script {
        entry: program.code_va + 4 * entry,
        instructions: 300,
        patches,
        later,
        first_budget: None,
        budgets: (rng.below(2) == 0).then(|| u64::from(rng.next()) | 1),
        live: None,
        status: status(rng, program.status),
        registers: match rng.below(2) {
            0 => Registers::Unusual(u64::from(rng.next()) | 1),
            _ => Registers::Plain,
        },
        backed: STORAGE,
    }
}

fn run_generated(rounds: u64) {
    let (mut turns, mut native, mut chained) = (0, 0, 0);
    let mut differences = Differences::default();
    for (index, program) in PROGRAMS.iter().enumerate() {
        let mut lanes = Lanes::cold();
        let chain = Chained::new(program);
        for round in 0..rounds {
            let mut rng = generated_rng(index, round);
            let script = generated_script(program, &mut rng);
            if rng.below(2) == 0 {
                lanes = Lanes::cold();
            }
            let label = format!("round {round}");
            let result = compare(program, &mut lanes, &script, &label, None);
            if let Some((dynamic, native_turns)) = differences.check(result) {
                turns += dynamic.turns.len() as u32;
                native += native_turns;
            }
            // From the start of the compiled part as often as from the entry.
            let entry = match rng.below(2) {
                0 => chain.compiled.start,
                _ => script.entry,
            };
            let script = Script { entry, ..script };
            chained += differences
                .check(chain.compare(program, &script, &label))
                .unwrap_or(0);
        }
    }
    println!("turns {turns} native {native} chained {chained}");
    differences.finish();
}

fn form_script(program: &Program, index: usize, entry: usize, round: u64) -> Script {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d
        ^ ((index * 1000 + entry) as u64) << 32
        ^ (round + 1));
    for _ in 0..4 {
        rng.next();
    }
    Script {
        entry: program.code_va + 4 * entry as u32,
        instructions: 6,
        patches: Vec::new(),
        later: Vec::new(),
        first_budget: None,
        budgets: None,
        live: None,
        status: match round {
            0 => program.status,
            // The other FR mode.
            1..=4 => program.status ^ 1 << 26,
            _ => status(&mut rng, program.status),
        },
        registers: match round {
            0 => Registers::Plain,
            _ => Registers::Unusual(u64::from(rng.next()) | 1),
        },
        backed: STORAGE,
    }
}

fn print_seen(index: usize, seen: &[bool]) {
    let seen: String = seen
        .iter()
        .map(|&seen| if seen { '1' } else { '0' })
        .collect();
    println!("seen {index} {seen}");
}

/// Enter every snippet of every program, and print which words ran natively.
fn run_forms(rounds: u64) {
    let mut differences = Differences::default();
    for (index, program) in PROGRAMS.iter().enumerate() {
        let mut seen = vec![false; program.code.len()];
        let mut lanes = Lanes::cold();
        for entry in (0..program.code.len()).step_by(SNIPPET_WORDS) {
            for round in 0..rounds {
                let script = form_script(program, index, entry, round);
                let label = format!("snippet {} round {round}", entry / SNIPPET_WORDS);
                differences.check(compare(
                    program,
                    &mut lanes,
                    &script,
                    &label,
                    Some(&mut seen),
                ));
            }
        }
        print_seen(index, &seen);
    }
    differences.finish();
}
