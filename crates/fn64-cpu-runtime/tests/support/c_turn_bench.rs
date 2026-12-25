type Runner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;
const BANK: BankId = BankId::new(1);
const STORAGE: usize = 0x8000;
const DATA_VA: u32 = 0x8000_6000;

fn direct(va: u32) -> u64 {
    va as i32 as u64
}

// Linked once against both O2 artifacts so the harness and runtime are identical.
fn measure(c: bool, rounds: usize) -> (f64, RecompContextEvidenceSnapshotV1, Vec<u8>, u32) {
    let mut bytes = vec![0; STORAGE];
    let mut mem = Rdram::new(&mut bytes);
    let mut ctx = RecompContext::new();
    ctx.set_r(29, direct(DATA_VA));
    mem.store_w(direct(DATA_VA), 7);
    for (index, word) in WORDS.iter().enumerate() {
        mem.store_w(direct(0x8000_1000 + index as u32 * 4), *word);
    }
    cpi::reset_icache();
    take_mmio_stall_cycles();
    fn64_cpu_runtime::discard_executable_write_boundary();
    let budget = InstructionBudget::new(64).unwrap();
    let start = std::time::Instant::now();
    for _ in 0..rounds {
        for (shard, &(rs, clang)) in PAIRS.iter().enumerate() {
            let runner = if c { clang } else { rs };
            for offset in (0..128).step_by(16) {
                let pc = 0x8000_1000 + (shard * 128 + offset) as u32 * 4;
                let run = runner(
                    ExecutionKey::new(BANK, GuestPc::new(pc)),
                    budget,
                    &mut ctx,
                    &mut mem,
                );
                assert_eq!(run.instructions, 16);
                let next = match run.exit {
                    BlockExit::Transfer(key) => key.pc,
                    BlockExit::ResolveTransfer { target_pc, .. } => target_pc,
                    exit => panic!("unexpected benchmark exit {exit:?}"),
                };
                assert_eq!(next.get(), pc + 64);
                ctx.cop0_count = ctx.cop0_count.wrapping_add(run.instructions);
            }
        }
    }
    let ns = start.elapsed().as_nanos() as f64 / (rounds * WORDS.len()) as f64;
    (
        ns,
        ctx.evidence_snapshot_v1(),
        bytes,
        take_mmio_stall_cycles(),
    )
}

fn main() {
    assert_eq!(WORDS.len(), PAIRS.len() * 128);
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..8 {
        let (a, ar, am, ac) = measure(round % 2 == 0, 1024);
        let (b, br, bm, bc) = measure(round % 2 != 0, 1024);
        assert_eq!(ar, br);
        assert_eq!(am, bm);
        assert_eq!(ac, bc);
        if round != 0 {
            times[round % 2].push(a);
            times[1 - round % 2].push(b);
        }
    }
    for (name, samples) in ["clang", "rustc"].into_iter().zip(&mut times) {
        samples.sort_by(f64::total_cmp);
        println!("{name} median {:.3} ns/instruction {samples:?}", samples[3]);
    }
}
