// Compiled by `tests/native_turns.rs` with the emitted shards and the `PROGRAMS`
// table behind it. Runs each program in both lanes and compares every turn.

#![allow(unused_imports)]
use fn64_cpu_runtime::{
    BankId, BlockExit, BlockRun, CpuException, CpuFault, CpuFaultKind, DynamicMappedUnitCatalogV1,
    ExecutionKey, GuestPc, InstructionBudget, Rdram, RecompContext,
    RecompContextEvidenceSnapshotV1, cpi, take_mmio_stall_cycles,
};

type Runner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;

struct Shard {
    start: u32,
    end: u32,
    run: Runner,
}

struct Program {
    name: &'static str,
    /// Live code from `code_va` on. The shards cover part of it.
    code_va: u32,
    code: &'static [u32],
    shards: &'static [Shard],
    /// Where proven code starts, if it does: the dynamic lane ends a block there.
    proven_va: Option<u32>,
    fr: bool,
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
}

const DATA_VA: u32 = 0x8000_6000;
const STORAGE: usize = 0x8000;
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
    random_phase: u32,
    gprs: [u64; 32],
}

struct Outcome {
    turns: Vec<Turn>,
    registers: RecompContextEvidenceSnapshotV1,
    storage: Vec<u8>,
}

/// Everything outside the machine that shapes one run.
struct Script {
    entry: u32,
    instructions: u32,
    patches: Vec<(u32, u32)>,
    /// `(turn, address, word)`: another writer, between two turns.
    later: Vec<(usize, u32, u32)>,
    /// Seeds the budget of each turn. `None` offers plenty.
    budgets: Option<u64>,
}

fn direct(va: u32) -> u64 {
    0xffff_ffff_0000_0000 | u64::from(va)
}

fn context(program: &Program) -> RecompContext {
    let mut ctx = RecompContext::new();
    ctx.cop0_status = 0x2000_0000 | u32::from(program.fr) << 26;
    for reg in 1..32 {
        ctx.set_r(reg, u64::from(reg as u32 * 0x0101));
    }
    ctx.set_r(29, direct(DATA_VA));
    // Code pointers, for stores into code and for register jumps.
    ctx.set_r(16, direct(program.code_va));
    ctx.set_r(
        17,
        direct(program.code_va + 4 * (program.code.len() as u32 / 2)),
    );
    ctx.set_r(31, direct(program.code_va + 8));
    // Instructions to store: `addiu t1, t1, 5` and `lw t0, 0(sp)`.
    ctx.set_r(18, 0x2529_0005);
    ctx.set_r(19, 0xffff_ffff_8fa8_0000);
    let mut snapshot = ctx.evidence_snapshot_v1();
    for (reg, fgr) in snapshot.physical_fgrs.iter_mut().enumerate() {
        // A different float in each half of each physical register.
        let low = 0x3f80_0000 + ((reg as u64) << 20);
        *fgr = (low + 0x0008_0000) << 32 | low;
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

fn exit_name(run: &BlockRun) -> String {
    match run.exit {
        // The live loop checkpoints a transfer too once the budget is spent.
        BlockExit::Checkpoint(key) | BlockExit::Transfer(key) => format!("to {}", key.pc),
        BlockExit::ResolveTransfer { target_pc, .. } => format!("to {target_pc}"),
        BlockExit::Yield(key) => format!("yield {}", key.pc),
        BlockExit::ResolveCall {
            target_pc, resume, ..
        } => format!("call {target_pc} {}", resume.pc),
        BlockExit::Fault(fault) => format!("fault {} {:?}", fault.at.pc, fault.kind),
        other => format!("{other:?}"),
    }
}

/// Run `script`, natively where `shards` allows. Returns the native turns too.
fn run(program: &Program, script: &Script, shards: &[Shard]) -> (Outcome, u32) {
    let mut storage = vec![0u8; STORAGE];
    let code_end = program.code_va + 4 * program.code.len() as u32;
    {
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
    }
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = context(program);
    let mut catalog = DynamicMappedUnitCatalogV1::new([0x5A; 32]).unwrap();
    cpi::reset_icache();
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
        let key = ExecutionKey::new(BANK, GuestPc::new(pc));
        let shard = shards
            .iter()
            .find(|shard| (shard.start..shard.end).contains(&pc));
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
                None
            }
            native => native,
        };
        native_turns += u32::from(run.is_some());
        let run = run.unwrap_or_else(|| {
            catalog
                .activate_and_run_basic_block_view(
                    key,
                    budget,
                    &mut ctx,
                    &mut mem,
                    |va| Some(va.to_guest_pc().get()) == program.proven_va,
                    |_| false,
                )
                .expect("the dynamic lane admits the block")
                .run
        });
        done += run.instructions;
        let registers = ctx.evidence_snapshot_v1();
        turns.push(Turn {
            pc,
            retired: run.instructions,
            stall: take_mmio_stall_cycles(),
            exit: exit_name(&run),
            random_phase: registers.cop0_random_phase,
            gprs: registers.gprs,
        });
        // A live runner charges Count between slices.
        ctx.cop0_count = ctx.cop0_count.wrapping_add(run.instructions);
        match next_pc(&run) {
            Some(next) => pc = next,
            None => break,
        }
    }
    let registers = ctx.evidence_snapshot_v1();
    drop(mem);
    (
        Outcome {
            turns,
            registers,
            storage,
        },
        native_turns,
    )
}

/// The dynamic run, and how many native turns matched it.
fn compare(program: &Program, script: &Script, label: &str) -> (Outcome, u32) {
    let (dynamic, _) = run(program, script, &[]);
    let (native, native_turns) = run(program, script, program.shards);
    let first = (0..dynamic.turns.len().max(native.turns.len()))
        .find(|&turn| dynamic.turns.get(turn) != native.turns.get(turn));
    if let Some(turn) = first {
        panic!(
            "{} {label}: turn {turn}\n dynamic {:x?}\n native  {:x?}",
            program.name,
            dynamic.turns.get(turn),
            native.turns.get(turn)
        );
    }
    if dynamic.registers != native.registers {
        let lines = |registers| {
            format!("{registers:#x?}")
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let differing: Vec<_> = lines(&dynamic.registers)
            .into_iter()
            .zip(lines(&native.registers))
            .filter(|(dynamic, native)| dynamic != native)
            .collect();
        let last = dynamic.turns.last();
        panic!(
            "{} {label}: registers differ: {differing:?} after {last:x?}",
            program.name
        );
    }
    assert!(
        dynamic.storage == native.storage,
        "{} {label}: memory differs",
        program.name
    );
    (dynamic, native_turns)
}

fn run_cases(cases: &[Case]) {
    for case in cases {
        let program = &PROGRAMS[case.program];
        let script = Script {
            entry: case.entry,
            instructions: case.instructions,
            patches: case.patches.to_vec(),
            later: Vec::new(),
            budgets: None,
        };
        let (dynamic, native_turns) = compare(program, &script, case.name);
        let stall: u32 = dynamic.turns.iter().map(|turn| turn.stall).sum();
        assert_eq!(stall, case.stall, "{}: stall", case.name);
        assert_eq!(
            native_turns, case.native_turns,
            "{}: native turns",
            case.name
        );
        assert_eq!(
            dynamic.registers.gprs[9] as u32, case.t1,
            "{}: t1",
            case.name
        );
    }
}

/// Words worth patching in: straight code, a load, its use, transfers, a trap.
const PATCHES: [u32; 8] = [
    0,
    0x2529_0005,
    0x8fa8_0000,
    0x0108_4821,
    0x1000_0003,
    0x03e0_0008,
    0xafa9_0010,
    0x4000_4800,
];

fn run_generated(rounds: u64) {
    let (mut turns, mut native) = (0, 0);
    for (index, program) in PROGRAMS.iter().enumerate() {
        for round in 0..rounds {
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (index as u64) << 32 ^ (round + 1));
            for _ in 0..4 {
                rng.next();
            }
            let words = program.code.len() as u32;
            let patch = |rng: &mut Rng| {
                let at = program.code_va + 4 * rng.below(words);
                (at, PATCHES[rng.below(PATCHES.len() as u32) as usize])
            };
            let patches = (0..rng.below(4)).map(|_| patch(&mut rng)).collect();
            let later = (0..rng.below(4))
                .map(|_| {
                    let (at, word) = patch(&mut rng);
                    (rng.below(12) as usize, at, word)
                })
                .collect();
            let script = Script {
                entry: program.code_va + 4 * rng.below(words),
                instructions: 300,
                patches,
                later,
                budgets: (rng.below(2) == 0).then(|| u64::from(rng.next()) | 1),
            };
            let (dynamic, native_turns) = compare(program, &script, &format!("round {round}"));
            turns += dynamic.turns.len() as u32;
            native += native_turns;
        }
    }
    println!("generated turns {turns} native {native}");
}
