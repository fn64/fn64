//! Counting idle loops through the dynamic catalog runner.
//!
//! The per-iteration oracle is the same guest under a two-instruction slice
//! budget, which leaves a batch no room. Every checkpoint of a batched run
//! must be one of the oracle's: same instant, same CPU state.

use super::*;
use fn64_cpu_runtime::cpi::UNCACHED_FETCH_EXTRA_CYCLES;
use fn64_cpu_runtime::DynamicMappedUnitCatalogV1;
use std::num::NonZeroUsize;

const STUB_BANK: BankId = BankId::new(0xC047);
const STUB_PC: GuestPc = GuestPc::new(0x8000_6000);
const THREAD: ThreadId = 0xC048;
/// Starts a cache line mid-page, so a block entered at the word before runs
/// into the loop.
const LOOP_PC: u32 = 0x8000_2040;
const UNCACHED: u32 = 0x2000_0000;
const B_SELF: u32 = 0x1000_FFFF;
const ADDIU_T0: u32 = 0x2508_0001;
const DADDIU_T0: u32 = 0x6508_0001;
const T0: usize = 8;
const T3: usize = 11;
const SINGLY: u32 = 2;
const RDRAM_LEN: usize = 0x10000;

thread_local! {
    static GUEST_ENTRY: Cell<u32> = const { Cell::new(LOOP_PC) };
}

fn stub_runner(
    entry: ExecutionKey,
    _budget: InstructionBudget,
    _ctx: &mut RsContext,
    _mem: &mut Rdram<'_>,
) -> BlockRun {
    let target_pc = GuestPc::new(GUEST_ENTRY.with(Cell::get));
    // On the issue clock the stub is a turn of its own.
    let exit = if fn64_cpu_runtime::cpi::issue_timing() {
        BlockExit::Checkpoint(ExecutionKey::new(entry.bank, target_pc))
    } else {
        BlockExit::ResolveTransfer {
            source_bank: entry.bank,
            target_pc,
        }
    };
    BlockRun::new(exit, 1)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Checkpoint {
    at: u64,
    count: u32,
    cpu: fn64_cpu_runtime::RecompContextEvidenceSnapshotV1,
}

struct Guest {
    _clock: super::clock_oracle::ClockGuard,
    // Accessed only through the pointer the booted thread also holds.
    rdram: *mut [u8],
}

impl Drop for Guest {
    fn drop(&mut self) {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
        // SAFETY: `boot` leaked this box, and the thread that shared it is gone.
        drop(unsafe { Box::from_raw(self.rdram) });
    }
}

impl Guest {
    fn boot(code: &[(u32, u32)], entry: u32, t0: u64, budget: u32) -> Self {
        Self::boot_with_static(code, entry, t0, budget, None)
    }

    fn boot_with_static(
        code: &[(u32, u32)],
        entry: u32,
        t0: u64,
        budget: u32,
        extra_bank: Option<(BankId, GuestPc, Vec<u32>, fn64_cpu_runtime::GeneratedBankFn)>,
    ) -> Self {
        Self::boot_with_kernel(code, entry, t0, budget, extra_bank, Default::default())
    }

    fn boot_with_kernel(
        code: &[(u32, u32)],
        entry: u32,
        t0: u64,
        budget: u32,
        extra_bank: Option<(BankId, GuestPc, Vec<u32>, fn64_cpu_runtime::GeneratedBankFn)>,
        kernel: fn64_runtime::KernelAuthority,
    ) -> Self {
        with_executor(|executor| {
            *executor = fn64_runtime::Executor::new_with_kernel_authority(kernel)
        });
        with_host(|host| *host = crate::HostState::default());
        fn64_cpu_runtime::cpi::reset_icache();
        fn64_cpu_runtime::take_mmio_stall_cycles();
        GUEST_ENTRY.with(|slot| slot.set(entry));
        let guest = Self {
            _clock: super::clock_oracle::ClockGuard::capture(),
            rdram: Box::into_raw(vec![0u8; RDRAM_LEN].into_boxed_slice()),
        };
        for &(pc, word) in code {
            guest.put(pc, word);
        }
        let mut program = BlockProgram::new();
        for (bank, pc, words, run) in std::iter::once((
            STUB_BANK,
            STUB_PC,
            vec![0],
            stub_runner as fn64_cpu_runtime::GeneratedBankFn,
        ))
        .chain(extra_bank)
        {
            program
                .register(
                    CodeBank::new(bank, pc, words).unwrap(),
                    GeneratedBankRunner::new_with_artifact_identity(
                        bank,
                        run,
                        ProgramArtifactIdentity::new([0x33; 32]),
                    ),
                )
                .unwrap();
        }
        let install = CatalogResolverInstallV1::new(
            CatalogBlockProgramV1::new(
                program,
                ExecutionKey::new(STUB_BANK, STUB_PC),
                InstructionBudget::new(budget).unwrap(),
            )
            .unwrap(),
            HostFunctionCatalogV1::new(Vec::new()).unwrap(),
            ProgramArtifactIdentity::new([0x44; 32]),
        );
        let mut context = test_boot_context(STUB_PC);
        context.gprs[T0] = t0;
        // SAFETY: the allocation outlives the thread; see `Drop`.
        unsafe {
            boot_thread0_catalog_program_with_dynamic_mapped_v1(
                guest.rdram.cast(),
                RDRAM_LEN,
                install,
                context,
                THREAD,
                10,
            );
        }
        guest
    }

    /// Store a guest word between steps, while no coroutine is running.
    fn put(&self, pc: u32, word: u32) {
        let offset = (pc & 0x1fff_ffff) as usize;
        // SAFETY: in bounds, and nothing else holds a reference between steps.
        unsafe {
            self.rdram
                .cast::<u8>()
                .add(offset)
                .cast::<u32>()
                .write(word.to_le())
        };
    }

    fn live(&self) -> CanonicalLiveBlockProgramV1 {
        with_host(|host| host.canonical_recompiled_program.clone()).unwrap()
    }

    fn limit_catalog(&self, capacity: usize) {
        *self.live().dynamic_units.borrow_mut() = Some(
            DynamicMappedUnitCatalogV1::new_with_capacity(
                fn64_cpu_runtime::dynamic_mapped_execution_build_receipt_v1().source_sha256(),
                NonZeroUsize::new(capacity).unwrap(),
            )
            .unwrap(),
        );
    }

    fn checkpoint(&self) -> Checkpoint {
        let publications = copy_canonical_thread_publications_v1();
        let [CanonicalThreadPublicationV1::Exact(evidence)] = publications.as_slice() else {
            panic!("expected one published checkpoint, got {publications:?}");
        };
        let mut cpu = evidence.cpu.clone();
        // The context's Count is the slice-start latch; the executor's is live.
        cpu.cop0_count = 0;
        Checkpoint {
            at: crate::sim_time(),
            count: with_executor(|executor| executor.cp0_count()),
            cpu,
        }
    }

    fn step(&self) -> Checkpoint {
        assert!(crate::run_one_step(), "the counting thread stays runnable");
        self.checkpoint()
    }

    /// Step until cycle `at`. On the issue clock the dynamic lane ends a turn at
    /// its entry stub and at every word that a span may not run.
    fn step_to(&self, at: u64) -> Checkpoint {
        loop {
            let checkpoint = self.step();
            if checkpoint.at >= at {
                return checkpoint;
            }
        }
    }

    fn t0(&self) -> u64 {
        self.checkpoint().cpu.gprs[T0]
    }

    fn arm_timer(&self, countdown: u64, interval: u64) {
        with_executor(|executor| {
            executor.set_timer(
                countdown,
                interval,
                fn64_runtime::RdramAddr::from_offset(0x800),
                1,
                THREAD,
            )
        });
    }

    fn trace_until(&self, end: u64) -> Vec<Checkpoint> {
        let mut trace = Vec::new();
        while crate::sim_time() < end {
            trace.push(self.step());
            assert!(trace.len() < 1_000_000);
        }
        trace
    }

    /// Step until a batch lands: more than one increment in one checkpoint.
    fn step_until_batched(&self) {
        self.step();
        for _ in 0..4 {
            let before = self.t0();
            if self.step().cpu.gprs[T0].wrapping_sub(before) > 1 {
                return;
            }
        }
        panic!("the loop never batched");
    }
}

fn pair(pc: u32, delay: u32) -> [(u32, u32); 2] {
    [(pc, B_SELF), (pc + 4, delay)]
}

/// Every batched checkpoint must be an oracle checkpoint, in order, and the
/// two runs must end on the same one.
fn assert_subsequence(batched: &[Checkpoint], oracle: &[Checkpoint]) {
    let mut remaining = oracle.iter();
    for checkpoint in batched {
        assert!(
            remaining.any(|step| step == checkpoint),
            "no single-step checkpoint equals {checkpoint:?}; nearest {:?}",
            oracle.iter().find(|step| step.at >= checkpoint.at)
        );
    }
    assert_eq!(batched.last(), oracle.last());
}

/// Run `code` batched past `until`, then singly to the same instant. Returns
/// `(batched checkpoints, oracle checkpoints)`, already compared.
fn compare_with_oracle(
    code: &[(u32, u32)],
    entry: u32,
    t0: u64,
    budget: u32,
    until: u64,
    arm: impl Fn(&Guest),
) -> (Vec<Checkpoint>, Vec<Checkpoint>) {
    let run = |budget, until| {
        let guest = Guest::boot(code, entry, t0, budget);
        arm(&guest);
        let trace = guest.trace_until(until);
        (trace, copy_dynamic_mapped_execution_telemetry_v1())
    };
    let (batched, batched_evidence) = run(budget, until);
    let (oracle, mut oracle_evidence) = run(SINGLY, batched.last().unwrap().at);
    assert_subsequence(&batched, &oracle);
    if entry & !UNCACHED == LOOP_PC {
        // The install identity covers the slice budget, the runs' one input
        // difference.
        oracle_evidence.resolver_install_sha256 = batched_evidence.resolver_install_sha256;
        assert_eq!(batched_evidence, oracle_evidence);
    }
    (batched, oracle)
}

#[test]
fn a_word_counter_batches_to_each_deadline_across_the_sign_boundary() {
    let (batched, single) = compare_with_oracle(
        &pair(LOOP_PC, ADDIU_T0),
        LOOP_PC,
        0x7FFF_FF00,
        4096,
        20_001,
        |guest| guest.arm_timer(1001, 777),
    );
    assert!(single.len() > 9_000, "{}", single.len());
    assert!(batched.len() < 60, "{}", batched.len());
}

#[test]
fn a_doubleword_counter_batches_to_each_deadline_across_the_wrap_boundary() {
    let (batched, single) = compare_with_oracle(
        &pair(LOOP_PC, DADDIU_T0),
        LOOP_PC,
        u64::MAX - 0x100,
        4096,
        20_001,
        |guest| guest.arm_timer(1001, 777),
    );
    assert!(single.len() > 9_000, "{}", single.len());
    assert!(batched.len() < 60, "{}", batched.len());
}

#[test]
fn a_counter_batch_stops_at_the_slice_budget() {
    for budget in [4, 5, 64, 1023] {
        let (batched, _) =
            compare_with_oracle(&pair(LOOP_PC, ADDIU_T0), LOOP_PC, 0, budget, 10_000, |_| {});
        for pair in batched.windows(2) {
            assert!(pair[1].at - pair[0].at <= u64::from(budget));
        }
    }
    let guest = Guest::boot(&pair(LOOP_PC, ADDIU_T0), LOOP_PC, 0, 65);
    guest.step();
    let before = guest.step().at;
    assert_eq!(
        guest.step().at - before,
        64,
        "32 whole iterations fit 65 cycles"
    );
}

/// No observer sees the turns of a batch, and the CPU run receipt counts them
/// (#1122).
#[cfg(feature = "turn-check")]
#[test]
fn observed_turns_and_batches_make_up_the_receipt() {
    thread_local! {
        static ADMITTED: Cell<u64> = const { Cell::new(0) };
    }
    let guest = Guest::boot(&pair(LOOP_PC, ADDIU_T0), LOOP_PC, 0, 4096);
    take_counter_loop_turns();
    set_dynamic_turn_observer(Some(DynamicTurnObserver {
        enter: |_, _, _| {},
        leave: |end, _, _| {
            let admitted = end.expect("every fetch of the loop succeeds").admitted;
            ADMITTED.set(ADMITTED.get() + u64::from(admitted));
        },
    }));
    let (_, receipt) = fn64_cpu_runtime::measure_cpu_run(|| guest.trace_until(20_001));
    set_dynamic_turn_observer(None);
    let (admitted, batches) = (ADMITTED.get(), take_counter_loop_turns());
    assert!(admitted > 0 && batches > 9_000, "{admitted} and {batches}");
    assert_eq!(admitted + batches, receipt.counts().dynamic_mapped_entries);
}

#[test]
fn an_uncached_counter_charges_every_fetch() {
    let iteration = u64::from(2 + 2 * UNCACHED_FETCH_EXTRA_CYCLES);
    for (delay, t0) in [(ADDIU_T0, 0x7FFF_FFF0), (DADDIU_T0, u64::MAX - 0x10)] {
        let (batched, single) = compare_with_oracle(
            &pair(LOOP_PC, delay),
            LOOP_PC | UNCACHED,
            t0,
            4096,
            100_001,
            |guest| guest.arm_timer(5_001, 7_001),
        );
        assert!(
            batched.len() * 10 < single.len(),
            "{} of {}",
            batched.len(),
            single.len()
        );
    }
    let guest = Guest::boot(&pair(LOOP_PC, ADDIU_T0), LOOP_PC | UNCACHED, 0, 4096);
    guest.step();
    let before = guest.step();
    let after = guest.step();
    let iterations = after.cpu.gprs[T0] - before.cpu.gprs[T0];
    assert_eq!(
        iterations,
        4096 / iteration,
        "stalls spend the slice budget"
    );
    assert_eq!(after.at - before.at, iterations * iteration);
}

/// Compare interrupts land in the loop through a longer block, the vector and
/// ERET; the handler samples Random, then re-arms.
#[test]
fn compare_interrupts_leave_the_counter_at_the_same_iteration() {
    let handler = 0x8000_0180;
    let code: Vec<(u32, u32)> = [
        (LOOP_PC - 20, 0x2409_03E9), // addiu $t1,$zero,1001
        (LOOP_PC - 16, 0x4089_5800), // mtc0 $t1,Compare
        (LOOP_PC - 12, 0x3C0A_3400), // lui $t2,0x3400
        (LOOP_PC - 8, 0x354A_8001),  // ori $t2,$t2,IM7|IE
        (LOOP_PC - 4, 0x408A_6000),  // mtc0 $t2,Status
        (LOOP_PC, B_SELF),
        (LOOP_PC + 4, ADDIU_T0),
        (handler, 0x256B_0001),      // addiu $t3,$t3,1
        (handler + 4, 0x400C_0800),  // mfc0 $t4,Random
        (handler + 8, 0x4009_5800),  // mfc0 $t1,Compare
        (handler + 12, 0x2529_0345), // addiu $t1,$t1,837
        (handler + 16, 0x4089_5800), // mtc0 $t1,Compare
        (handler + 20, 0x0000_0000), // nop
        (handler + 24, 0x4200_0018), // eret
    ]
    .into();
    let (batched, oracle) =
        compare_with_oracle(&code, LOOP_PC - 20, 0x7FFF_F800, 4096, 40_000, |_| {});
    let interrupts = batched.last().unwrap().cpu.gprs[T3];
    assert!(interrupts > 15, "{interrupts}");
    assert!(
        batched.len() * 50 < oracle.len(),
        "{} of {}",
        batched.len(),
        oracle.len()
    );
}

fn panic_message(result: std::thread::Result<()>) -> String {
    let payload = result.expect_err("the standalone pair must be refused");
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_string())
        })
        .expect("text panic")
}

/// Run until the guest traps; returns the last checkpoint and the trap text.
fn run_to_trap(guest: &Guest) -> (Checkpoint, String) {
    let mut last = guest.step();
    loop {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            last = guest.step();
        }));
        if result.is_err() {
            return (last, panic_message(result));
        }
        assert!(last.at < 10_000, "the guest never trapped");
    }
}

fn longer_block(delay: u32) -> [(u32, u32); 3] {
    [
        (LOOP_PC - 4, 0x3529_0001),
        (LOOP_PC, B_SELF),
        (LOOP_PC + 4, delay),
    ]
}

/// The longer block and the pair evict each other, and the slab index each
/// one's telemetry was recorded under is reused by the other.
#[test]
fn a_full_catalog_runs_and_counts_like_a_roomy_one() {
    for delay in [ADDIU_T0, DADDIU_T0] {
        for budget in [SINGLY, 3, 4096] {
            let run = |capacity| {
                let guest = Guest::boot(&longer_block(delay), LOOP_PC - 4, 0, budget);
                guest.limit_catalog(capacity);
                guest.arm_timer(1001, 777);
                let trace = guest.trace_until(20_001);
                (trace, copy_dynamic_mapped_execution_telemetry_v1())
            };
            let (roomy, roomy_evidence) = run(8);
            let (full, full_evidence) = run(1);
            assert_eq!(full, roomy);
            assert_eq!(full_evidence, roomy_evidence);
            assert_eq!(full_evidence.aggregates.len(), 2);
        }
    }
}

#[test]
fn a_reserved_bank_invents_no_increment() {
    let probe = Guest::boot(&pair(LOOP_PC, ADDIU_T0), LOOP_PC, 0, 4096);
    probe.step();
    let evidence = copy_dynamic_mapped_execution_telemetry_v1();
    let [unit] = evidence.aggregates.as_slice() else {
        panic!("one pair");
    };
    let pair_bank = unit.admitted_entry.bank;
    drop(probe);

    let guest = Guest::boot_with_static(
        &longer_block(ADDIU_T0),
        LOOP_PC - 4,
        0,
        4096,
        Some((pair_bank, INSTALL_PC, vec![0], stub_runner)),
    );
    let (last, message) = run_to_trap(&guest);
    assert!(message.contains("reserved_static=true"), "{message}");
    assert_eq!(last.cpu.gprs[T0], 1, "the longer block's own delay slot");
}

#[test]
fn a_longer_block_batches_only_after_the_pair_has_run_on_its_own() {
    let guest = Guest::boot(&longer_block(ADDIU_T0), LOOP_PC - 4, 0, 4096);
    assert_eq!(guest.step().cpu.gprs[T0], 1, "the longer block");
    assert_eq!(guest.step().cpu.gprs[T0], 2, "the pair is admitted");
    assert!(
        guest.step().cpu.gprs[T0] > 1_000,
        "its own round trip batches"
    );
}

#[test]
fn a_changed_pair_does_not_batch_until_it_is_admitted_again() {
    for capacity in [8, 1] {
        let guest = Guest::boot(&pair(LOOP_PC, ADDIU_T0), LOOP_PC, 0, 4096);
        guest.limit_catalog(capacity);
        guest.step_until_batched();
        for delay in [DADDIU_T0, ADDIU_T0] {
            guest.put(LOOP_PC + 4, delay);
            let before = guest.t0();
            assert_eq!(
                guest.step().cpu.gprs[T0],
                before + 1,
                "{delay:#010x} is new here"
            );
            guest.step_until_batched();
        }
        guest.put(LOOP_PC + 4, 0x2508_0002); // addiu $t0,$t0,2
        for _ in 0..5 {
            let before = guest.t0();
            assert_eq!(guest.step().cpu.gprs[T0], before + 2);
        }
    }
}

#[test]
fn a_loop_without_an_idle_horizon_stays_single_stepped() {
    let guest = Guest::boot(&pair(LOOP_PC, ADDIU_T0), LOOP_PC, 0, 4096);
    guest.step_until_batched();
    with_executor(|executor| executor.set_thread_pri(THREAD, 0));
    let before = guest.t0();
    assert_eq!(
        guest.step().cpu.gprs[T0],
        before + 1,
        "an idle-drain priority has no horizon"
    );
}

/// Warm a non-idle loop, then arm Compare between dispatches. The loop has
/// three straight instructions and a branch pair, so both a straight exit
/// and a match inside the pair are reachable without a cache miss.
#[test]
fn dynamic_compare_deadline_bounds_ip7_delivery() {
    let handler = 0x8000_0180;
    let code = [
        (LOOP_PC - 12, 0x3C0A_3400), // lui t2,0x3400
        (LOOP_PC - 8, 0x354A_8001),  // ori t2,t2,IM7|IE
        (LOOP_PC - 4, 0x408A_6000),  // mtc0 t2,Status
        (LOOP_PC, ADDIU_T0),
        (LOOP_PC + 4, ADDIU_T0),
        (LOOP_PC + 8, ADDIU_T0),
        (LOOP_PC + 12, 0x1000_FFFC), // b LOOP_PC
        (LOOP_PC + 16, ADDIU_T0),
        (handler, 0x256B_0001), // addiu t3,t3,1
        (handler + 4, B_SELF),
        (handler + 8, 0),
    ];
    for ticks in 1..=10 {
        let guest = Guest::boot(&code, LOOP_PC - 12, 0, 4096);
        for _ in 0..4 {
            guest.step();
        }
        let deadline = with_executor(|e| {
            e.write_cp0_compare(e.cp0_count().wrapping_add(ticks));
            e.cp0_compare_match_instant().get()
        });
        let mut checkpoint = guest.step();
        while checkpoint.at < deadline {
            let next = guest.step();
            assert!(next.at > checkpoint.at);
            checkpoint = next;
        }
        assert!(with_executor(|e| e.cp0_timer_pending()));
        assert!(
            checkpoint.at <= deadline + 1,
            "IP7 at {}, due {deadline}",
            checkpoint.at
        );
        let delivered = guest.step();
        assert_eq!(delivered.cpu.gprs[T3], 1);
        assert_eq!(delivered.cpu.gprs[T0], checkpoint.cpu.gprs[T0]);
        assert_ne!(delivered.cpu.cop0_cause & 0x8000, 0);
    }
}

#[test]
fn clock_oracle_m1_same_issue_after_real_coroutine_resume() {
    // The entry stub and EPC write retire before the Count read. The first
    // budget of each clock suspends the guest between the write and the read,
    // the second does not. On the issue clock the stub is a turn of its own.
    use fn64_runtime::TimingRevision::{Block, Issue};
    for (budget, revision) in [(2, Block), (4, Block), (1, Issue), (4, Issue)] {
        let guest = Guest::boot(
            &[
                (LOOP_PC, 0x4080_7000),
                (LOOP_PC + 4, 0x4008_4800),
                (LOOP_PC + 8, 0),
            ],
            LOOP_PC,
            0,
            budget,
        );
        super::super::execution::select_clock(revision);
        warm_icache(&[GuestPc::new(LOOP_PC)]);
        let end = guest.step_to(4);
        let at = if (budget, revision) == (4, Issue) {
            5
        } else {
            4
        };
        assert_eq!((end.at, u64::from(end.count)), (at, at / 2));
        // Two cycles (entry stub + EPC write) precede this instruction in
        // every schedule; Protocol 31 includes mmio_turn_base() on Block so
        // both clocks read 1 whether or not the budget splits between turns.
        assert_eq!(end.cpu.gprs[T0], 1);
    }
}

#[test]
fn clock_oracle_uncached_inert_spin_charges_each_repeated_fetch() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    let run = |revision, budget| {
        let guest = Guest::boot(&pair(LOOP_PC, 0), LOOP_PC | UNCACHED, 0, budget);
        super::super::execution::select_clock(revision);
        let steps = guest.trace_until(321);
        assert_eq!(steps.last().unwrap().at, 321);
        steps
    };
    // One synthetic stub instruction, then four pairs at 40 cycles per word.
    let single = run(Issue, SINGLY);
    assert_eq!(single.last().unwrap().cpu.cop0_random_phase, 8);
    let legacy = run(Block, 321);
    assert_eq!(legacy.len(), 1);
    // After the first real pair, legacy spends the remaining 240 cycles
    // on 120 more pairs. Random exposes the over-retirement.
    assert_eq!(legacy[0].cpu.cop0_random_phase, 242 % 32);
    // The stub is a turn of its own.
    let batched = run(Issue, 321);
    assert_eq!(batched.len(), 2);
    assert_eq!(batched[1].cpu.cop0_random_phase, 8);
    assert_eq!(batched[1], *single.last().unwrap());
}

#[test]
fn clock_oracle_requested_store_boundary_suspends_before_count() {
    use fn64_clock_fixtures as code;
    use fn64_runtime::TimingRevision::{Block, Issue};
    const PC: u32 = 0x8000_2000;
    fn executable(event: GuestWriteEvent) -> GuestWriteBoundary {
        assert_eq!(event.range(), (0x2000, 4));
        GuestWriteBoundary::ExecutableChanged
    }
    let words = code::STORE
        .iter()
        .enumerate()
        .map(|(i, &w)| (PC + 4 * i as u32, w))
        .collect::<Vec<_>>();
    for revision in [Block, Issue] {
        for runner in [
            None,
            Some(code::store as fn64_cpu_runtime::GeneratedBankFn),
            Some(code::store_fixed),
        ] {
            for boundary in [false, true] {
                let guest = Guest::boot_with_static(
                    &words,
                    PC,
                    GuestPc::new(PC).sign_extended(),
                    4,
                    runner.map(|run| (INSTALL_BANK, GuestPc::new(PC), code::STORE.to_vec(), run)),
                );
                super::super::execution::select_clock(revision);
                warm_dcache(PC);
                warm_icache(&[GuestPc::new(PC)]);
                // The completed store replaces itself. Request a boundary
                // on its executable page without changing the allowance.
                let old = fn64_cpu_runtime::set_guest_write_boundary_observer(
                    boundary.then_some(executable),
                );
                let first = guest.step_to(2);
                fn64_cpu_runtime::set_guest_write_boundary_observer(old);
                let issue = revision == Issue;
                // There the stub does not use up the span's allowance.
                let whole = 4 + u64::from(issue);
                assert_eq!(first.at, if boundary { 2 } else { whole });
                assert_eq!(first.cpu.gprs[9], u64::from(!boundary));
                let end = if boundary { guest.step() } else { first };
                assert_eq!(end.cpu.gprs[9], 1);
                assert_eq!(end.at, if boundary { 6 } else { whole });
                assert_eq!(
                    copy_dynamic_mapped_execution_telemetry_v1()
                        .aggregates
                        .is_empty(),
                    runner.is_some()
                );
            }
        }
    }
}

#[test]
fn clock_oracle_load_interlock_survives_a_real_resume() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    // Each budget suspends right after the load. The next turn is two words on
    // the block clock, and one word with its stall on the issue clock.
    for (revision, budget) in [(Block, 2), (Issue, 1)] {
        let guest = Guest::boot(
            &[
                (LOOP_PC, 0x8d09_0000),
                (LOOP_PC + 4, 0x0129_5021),
                (LOOP_PC + 8, 0),
            ],
            LOOP_PC,
            GuestPc::new(0x8000_4000).sign_extended(),
            budget,
        );
        guest.put(0x8000_4000, 3);
        super::super::execution::select_clock(revision);
        warm_dcache(0x8000_4000);
        warm_icache(&[GuestPc::new(LOOP_PC)]);
        assert_eq!(guest.step_to(2).at, 2);
        let next = guest.step();
        assert_eq!((next.at, next.cpu.gprs[10]), (4, 6));
    }
}

#[test]
fn clock_oracle_actual_thread_switch_drops_the_load() {
    use fn64_cpu_runtime::cpi;
    let guest = Guest::boot(
        &[
            (LOOP_PC - 8, 0x340a_8001), // ori t2,zero,IM7|IE
            (LOOP_PC - 4, 0x408a_6000), // mtc0 t2,Status
            (LOOP_PC, 0x8d09_0000),
            (LOOP_PC + 4, 0x0129_5021),
            (LOOP_PC + 8, 0),
        ],
        LOOP_PC - 8,
        GuestPc::new(0x8000_4000).sign_extended(),
        1,
    );
    super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
    warm_dcache(0x8000_4000);
    warm_icache(&[GuestPc::new(LOOP_PC - 8), GuestPc::new(LOOP_PC)]);
    assert_eq!(guest.step_to(4).at, 4);
    assert_eq!(cpi::predecessor(), Some(0x8d09_0000));
    with_executor(|e| {
        e.create_thread(THREAD + 1, 11, |_, _| {
            assert_eq!(cpi::predecessor(), None);
            cpi::retire_straight(0x8d09_0000);
        });
        e.start_thread(THREAD + 1);
    });
    assert!(crate::run_one_step());
    assert_eq!(cpi::predecessor(), Some(0x8d09_0000));
    let before = crate::sim_time();
    assert_eq!(guest.step().at - before, 1);
}

#[test]
fn clock_oracle_syscall_discards_a_pending_load_before_the_handler_reads_it() {
    use fn64_clock_fixtures as code;
    use fn64_cpu_runtime::cpi;
    let pc = 0x8000_2000;
    let vector = 0x8000_0180;
    for runner in [
        None,
        Some(code::trap as fn64_cpu_runtime::GeneratedBankFn),
        Some(code::trap_sparse),
    ] {
        let guest = Guest::boot_with_static(
            &[
                (pc, code::TRAP[0]),     // lw t1,0(t0)
                (pc + 4, code::TRAP[1]), // syscall
                (vector, 0x252b_0001),   // addiu t3,t1,1
                (vector + 4, 0),
            ],
            pc,
            GuestPc::new(0x8000_4000).sign_extended(),
            1,
            runner.map(|run| (INSTALL_BANK, GuestPc::new(pc), code::TRAP.to_vec(), run)),
        );
        guest.put(0x8000_4000, 41);
        super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
        warm_dcache(0x8000_4000);
        warm_icache(&[pc, vector].map(GuestPc::new));
        assert_eq!(guest.step_to(2).at, 2); // Entry stub and load.
        assert_eq!(cpi::predecessor(), Some(code::TRAP[0]));
        // The step enters the exception and pays its two cycles.
        assert_eq!(guest.step().at, 5);
        assert_eq!(cpi::predecessor(), None);
        assert_eq!(
            copy_dynamic_mapped_execution_telemetry_v1().aggregates.is_empty(),
            runner.is_some()
        );
        let delivered = guest.step();
        assert_eq!(delivered.cpu.cop0_epc, GuestPc::new(pc + 4).sign_extended());
        assert_eq!(delivered.cpu.cop0_cause & 0x8000_007c, 8 << 2);
        assert_eq!(delivered.cpu.gprs[T3], 42);
        // No load interlock in the handler.
        assert_eq!(delivered.at, 6);
    }
}

#[test]
fn clock_oracle_timer_interrupt_discards_a_load_before_the_handler_reads_it() {
    use fn64_cpu_runtime::cpi;
    let vector = 0x8000_0180;
    let guest = Guest::boot(
        &[
            (LOOP_PC - 8, 0x340a_8001), // ori t2,zero,IM7|IE
            (LOOP_PC - 4, 0x408a_6000), // mtc0 t2,Status
            (LOOP_PC, 0x8d09_0000),     // lw t1,0(t0)
            (LOOP_PC + 4, ADDIU_T0),
            (vector, 0x252b_0001), // addiu t3,t1,1
            (vector + 4, 0),
            (vector + 8, 0),
            (vector + 12, 0),
        ],
        LOOP_PC - 8,
        GuestPc::new(0x8000_4000).sign_extended(),
        1,
    );
    super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
    with_executor(|e| e.restore_cp0_clock(0, 2, false));
    warm_dcache(0x8000_4000);
    warm_icache(&[LOOP_PC - 8, LOOP_PC, vector].map(GuestPc::new));
    assert_eq!(guest.step_to(4).at, 4);
    assert!(with_executor(|e| e.cp0_timer_pending()));
    assert_eq!(cpi::predecessor(), Some(0x8d09_0000));
    // The consumer's cycle, two for the exception, and one word without a stall.
    let delivered = guest.step_to(8);
    assert_eq!(delivered.cpu.cop0_epc, GuestPc::new(LOOP_PC + 4).sign_extended());
    assert_eq!(delivered.cpu.cop0_cause & 0x8000_807c, 0x8000);
    assert_eq!(delivered.cpu.gprs[T3], 1);
    assert_eq!(delivered.at, 8);
}

/// Whether the dynamic lane ran any of `words`, the program of
/// [`timing_writer`].
fn ran_dynamically(words: &[u32]) -> bool {
    let program = 0x8000_2000..0x8000_2000 + 4 * words.len() as u32;
    let units = copy_dynamic_mapped_execution_telemetry_v1().aggregates;
    units
        .iter()
        .any(|unit| program.contains(&unit.admitted_entry.pc.get()))
}

fn timing_writer(
    words: &[u32],
    runner: Option<fn64_cpu_runtime::GeneratedBankFn>,
    value: u32,
    budget: u32,
    revision: fn64_runtime::TimingRevision,
) -> Guest {
    const PC: u32 = 0x8000_2000;
    let code = words
        .iter()
        .enumerate()
        .map(|(i, &word)| (PC + 4 * i as u32, word))
        .collect::<Vec<_>>();
    let guest = Guest::boot_with_static(
        &code,
        PC,
        u64::from(value),
        budget,
        runner.map(|run| (INSTALL_BANK, GuestPc::new(PC), words.to_vec(), run)),
    );
    super::super::execution::select_clock(revision);
    warm_icache(&[GuestPc::new(PC)]);
    guest
}

#[test]
fn clock_oracle_quit_during_input_wait_discards_the_held_compare_write() {
    quit_during_input_wait(fn64_runtime::TimingRevision::Issue);
    quit_during_input_wait(fn64_runtime::TimingRevision::Block);
}

fn quit_during_input_wait(revision: fn64_runtime::TimingRevision) {
    use crate::pi::write_raw_mmio_word;
    use fn64_runtime::{
        bounded_input_loopback, ControllerInputWait, ControllerPollOrdinal, ControllerPort,
        ControllerPortSet, EmulatedInstant, ExecutorControlInvariantError, KernelAuthority,
        NetplaySessionId, TimingRevision,
    };
    let guest = Guest::boot_with_kernel(
        &[(LOOP_PC, 0), (LOOP_PC + 4, 0), (LOOP_PC + 8, 0x4088_5800)], // mtc0 t0,Compare
        LOOP_PC,
        4,
        4,
        None,
        KernelAuthority::guest_kernel(),
    );
    super::super::execution::select_clock(revision);
    warm_icache(&[GuestPc::new(LOOP_PC)]);
    let session = NetplaySessionId::from_bytes([0x41; 16]);
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let ordinal = ControllerPollOrdinal::new(0);
    let (_ingress, source) =
        bounded_input_loopback(session, ports, NonZeroUsize::new(1).unwrap(), ordinal).unwrap();
    let _input =
        crate::AuthoritativeControllerInput::install(Box::new(source), session, ports, ordinal)
            .unwrap();
    // Parse a one-port read-buttons frame, then start the SI read with no input.
    let frame = crate::test_support::port1_read_buttons_frame();
    for (i, bytes) in frame.chunks_exact(4).enumerate() {
        guest.put(
            0x8000_4000 + i as u32 * 4,
            u32::from_be_bytes(bytes.try_into().unwrap()),
        );
    }
    assert!(write_raw_mmio_word(0xa480_0000, 0x4000));
    assert!(write_raw_mmio_word(0xa480_0010, 0x1fc0_07c0));
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
    assert!(write_raw_mmio_word(0xa480_0018, 0));
    assert!(write_raw_mmio_word(0xa480_0000, 0x4000));
    assert!(write_raw_mmio_word(0xa480_0004, 0x1fc0_07c0));
    let poll = crate::next_device_deadline().unwrap();
    // The stub, two NOPs and then the write, whose cycle ends at the missing poll.
    // The issue clock takes them in turns, the block clock in one checkpoint, which
    // the poll ends too.
    let turns = match revision {
        TimingRevision::Issue => 3,
        TimingRevision::Block => 1,
    };
    crate::advance_virtual_time(poll - 4);
    with_executor(|exec| exec.restore_cp0_clock(0, 77, false));

    // The time target has passed to the ABI, but the executor still owes the write.
    for _ in 0..turns {
        assert_eq!(crate::controller_input_wait(), None);
        assert!(crate::run_one_step());
    }
    let wait = ControllerInputWait { ordinal };
    assert_eq!(crate::controller_input_wait(), Some(wait));
    let stopped = match revision {
        TimingRevision::Issue => poll - 1,
        TimingRevision::Block => poll - 4,
    };
    assert_eq!(crate::si::held_controller_time_target(), Some(poll));
    assert_eq!(crate::sim_time(), stopped);
    with_executor(|exec| {
        // The block clock has the new Compare already, and its place three
        // cycles into the checkpoint (1-cycle entry stub + 2 NOPs).
        let (compare, owed) = match revision {
            TimingRevision::Issue => (77, poll),
            TimingRevision::Block => (4, stopped + 3),
        };
        assert_eq!(exec.cp0_compare(), compare);
        assert_eq!(
            exec.validate_control_evidence_invariants(),
            Err(ExecutorControlInvariantError::UncommittedTimeTarget(
                EmulatedInstant::new(owed)
            ))
        );
    });
    assert!(matches!(
        crate::save_state::capture(),
        Err(crate::save_state::SaveStateError::Busy("the CPU thread is not parked"))
    ));
    assert_eq!(
        crate::simulation_state_digest(),
        Err(crate::SimulationStateDigestError::Waiting(wait))
    );
    assert_eq!(crate::teardown_and_reset_session().reclaimed_coroutines, 1);
    assert_eq!(crate::controller_input_wait(), None);
    assert_eq!(crate::sim_time(), 0);
    assert_eq!(with_executor(|exec| exec.cp0_compare()), 0);
}

#[test]
fn clock_oracle_count_write_resets_phase_only_at_completion() {
    use fn64_clock_fixtures as code;
    use fn64_runtime::TimingRevision::{Block, Issue};
    for runner in [
        None,
        Some(code::set_count as fn64_cpu_runtime::GeneratedBankFn),
        Some(code::set_count_fixed),
        Some(code::set_count_sparse),
    ] {
        for (revision, budget) in [(Block, 3), (Issue, 3), (Issue, 6), (Issue, 2)] {
            let guest = timing_writer(code::SET_COUNT, runner, 41, budget, revision);
            if budget == 2 {
                let pause = guest.step_to(2);
                assert_eq!((pause.at, pause.count), (2, 1));
            }
            let end = guest.step_to(3);
            let phase = with_executor(|e| e.cp0_count_phase());
            if revision == Block {
                assert_eq!((end.at, end.count, phase), (3, 41, 0));
                continue;
            }
            assert_eq!((end.at, end.count, phase), (3, 41, 0));
            assert_eq!(end.cpu.gprs[9], 0);
            assert_eq!(
                copy_dynamic_mapped_execution_telemetry_v1().aggregates.is_empty(),
                runner.is_some()
            );
            let mut next = guest.step();
            if budget == 2 {
                next = guest.step();
            }
            assert_eq!((next.cpu.gprs[9], next.cpu.gprs[10]), (41, 42));
        }
    }
}

#[test]
fn clock_oracle_compare_acknowledges_even_a_match_on_the_last_cycle() {
    use fn64_clock_fixtures as code;
    use fn64_runtime::TimingRevision::{Block, Issue};
    for runner in [
        None,
        Some(code::ack as fn64_cpu_runtime::GeneratedBankFn),
        Some(code::ack_fixed),
        Some(code::ack_sparse),
    ] {
        for revision in [Block, Issue] {
            let guest = timing_writer(code::ACK, runner, 2, 8, revision);
            with_executor(|e| e.restore_cp0_clock(0, 2, false));
            let end = guest.step_to(4);
            assert_eq!((end.at, end.count), (4, 2));
            with_executor(|e| {
                assert_eq!(e.cp0_compare(), 2);
                assert_eq!(e.cp0_timer_pending(), revision == Block);
                assert_eq!(e.cp0_compare_match_instant().get(), 4 + (1u64 << 33));
            });
            assert_eq!(guest.step().cpu.gprs[9], 2);
        }
        // No old match caps this slice. The write itself must end it,
        // with the new deadline constraining the following dispatch.
        let guest = timing_writer(code::ACK, runner, 3, 8, Issue);
        with_executor(|e| e.restore_cp0_clock(0, 77, true));
        assert_eq!(guest.step_to(4).at, 4);
        assert_eq!(
            copy_dynamic_mapped_execution_telemetry_v1().aggregates.is_empty(),
            runner.is_some()
        );
        with_executor(|e| {
            assert_eq!(e.cp0_compare_match_instant().get(), 6);
            assert!(!e.cp0_timer_pending());
        });
        let next = guest.step_to(6);
        assert_eq!((next.at, next.cpu.gprs[9]), (6, 2));
        assert!(with_executor(|e| e.cp0_timer_pending()));
    }
}

#[test]
fn clock_oracle_warm_slot_write_cuts_before_the_following_count_sample() {
    use fn64_clock_fixtures as code;
    use fn64_cpu_runtime::GeneratedBankFn;
    use fn64_runtime::TimingRevision::{Block, Issue};
    use fn64_runtime::executor::Cp0TimingWrite::{Compare, Count};
    for (words, dense, sparse, write) in [
        (
            code::SET_SLOT,
            code::set_slot as GeneratedBankFn,
            code::set_slot_sparse as GeneratedBankFn,
            Count(41),
        ),
        (code::ACK_SLOT, code::ack_slot, code::ack_slot_sparse, Compare(3)),
    ] {
        let (Count(value) | Compare(value)) = write;
        for runner in [None, Some(dense), Some(sparse)] {
            for revision in [Block, Issue] {
                let guest = timing_writer(words, runner, value, 7, revision);
                with_executor(|e| e.restore_cp0_clock(0, 77, false));
                // All seven words fit, including the stub and trailing guard
                // pair. Neither a cold fetch nor the old Compare can cut early.
                let end = guest.step_to(3);
                let clock = with_executor(|e| {
                    (end.count, e.cp0_count_phase(), e.cp0_compare(), e.cp0_timer_pending())
                });
                if revision == Block && matches!(write, Compare(_)) {
                    assert_eq!((end.at, clock, end.cpu.gprs[9]), (7, (3, 1, 3, true), 1));
                    continue;
                }
                assert_eq!((end.at, end.cpu.gprs[9]), (3, 0));
                let expected = match (revision, write) {
                    // The block anchor uses the prefix before the indivisible
                    // pair. The slot's remaining cycle advances the new phase.
                    (Block, Count(_)) => ((41, 1, 77, false), 41),
                    (Issue, Count(_)) => ((41, 0, 77, false), 41),
                    (_, Compare(_)) => ((1, 1, 3, false), 1),
                };
                assert_eq!((clock, guest.step().cpu.gprs[9]), expected);
                assert_eq!(ran_dynamically(words), runner.is_none());
            }
        }
    }
}

#[test]
fn clock_oracle_slot_count_write_lands_one_cycle_late_on_a_misaligned_target() {
    use fn64_clock_fixtures as code;
    let pc = 0x8000_2000;
    let vector = 0x8000_0180;
    let mut observations = Vec::new();
    for runner in [
        None,
        Some(code::fault_slot as fn64_cpu_runtime::GeneratedBankFn),
        Some(code::fault_slot_sparse),
    ] {
        let guest = Guest::boot_with_static(
            &[
                (pc, code::FAULT_SLOT[0]), // jr t0
                (pc + 4, code::FAULT_SLOT[1]), // mtc0 zero,Count
                (vector, 0),
                (vector + 4, 0x4009_4800), // mfc0 t1,Count
            ],
            pc,
            GuestPc::new(pc + 1).sign_extended(),
            4,
            runner.map(|run| (INSTALL_BANK, GuestPc::new(pc), code::FAULT_SLOT.to_vec(), run)),
        );
        super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
        warm_icache(&[pc, vector].map(GuestPc::new));
        let fault = guest.step_to(6);
        let phase = with_executor(|e| e.cp0_count_phase());
        let handler = guest.step();
        assert_eq!(handler.cpu.cop0_epc, GuestPc::new(pc + 1).sign_extended());
        assert_eq!(handler.cpu.cop0_cause & 0x8000_007c, 4 << 2);
        observations.push((fault.at, fault.count, phase, handler.cpu.gprs[9]));
    }
    // The slot writes Count at the end of cycle 3. The fault then has a cycle of
    // its own and two for the exception, and Count reads after one more word:
    // four cycles in all (#1057).
    assert_eq!(observations, [(6, 1, 1, 2); 3]);
}

#[test]
fn clock_oracle_slot_count_write_keeps_the_old_wrap_match() {
    use fn64_clock_fixtures as code;
    for runner in [
        None,
        Some(code::set_slot as fn64_cpu_runtime::GeneratedBankFn),
        Some(code::set_slot_sparse),
    ] {
        let guest = timing_writer(
            code::SET_SLOT,
            runner,
            7,
            8,
            fn64_runtime::TimingRevision::Issue,
        );
        fn64_cpu_runtime::cpi::reset_icache();
        with_executor(|e| e.restore_cp0_clock(u32::MAX - 1, 0, false));
        // Cold branch pair costs 51 cycles. The old Count wraps on cycle
        // four, before the slot writes Count at the end of cycle 52.
        let end = guest.step_to(52);
        assert_eq!(end.at, 52);
        assert!(with_executor(|e| e.cp0_timer_pending()));
        assert_eq!(end.count, 7);
        assert_eq!(guest.step().cpu.gprs[9], 7);
        assert_eq!(ran_dynamically(code::SET_SLOT), runner.is_none());
    }
}

/// A program that writes Compare t1, t0 ahead of a Count it reads, and then
/// polls Cause in a loop that counts in t3.
struct CompareWriter<'a> {
    words: &'a [u32],
    runner: Option<fn64_cpu_runtime::GeneratedBankFn>,
    offset: i32,
    budget: u32,
    revision: fn64_runtime::TimingRevision,
}

impl CompareWriter<'_> {
    const PC: u32 = 0x8000_2000;

    fn boot(&self, words: &[u32], runner: Option<fn64_cpu_runtime::GeneratedBankFn>) -> Guest {
        let code: Vec<_> = (Self::PC..).step_by(4).zip(words.iter().copied()).collect();
        let bank = runner.map(|run| (INSTALL_BANK, GuestPc::new(Self::PC), words.to_vec(), run));
        let offset = i64::from(self.offset) as u64;
        let guest = Guest::boot_with_static(&code, Self::PC, offset, self.budget, bank);
        super::super::execution::select_clock(self.revision);
        guest
    }

    /// How far Compare is ahead of Count when the write takes effect. The same
    /// program tells, with a Count read in place of one instruction: of the
    /// MTC0 under the block clock, of the one behind it under the issue clock.
    fn ahead(&self) -> i32 {
        const MTC0_T1_COMPARE: u32 = 0x4089_5800;
        const MFC0_T2_CAUSE: u32 = 0x400A_6800;
        const MFC0_T4_COUNT: u32 = 0x400C_4800;
        let probed = match self.revision {
            fn64_runtime::TimingRevision::Block => MTC0_T1_COMPARE,
            fn64_runtime::TimingRevision::Issue => MFC0_T2_CAUSE,
        };
        let mut twin = self.words.to_vec();
        *twin.iter_mut().find(|word| **word == probed).unwrap() = MFC0_T4_COUNT;
        // A longer turn of the issue clock runs into the loop's next read.
        let budget = match self.revision {
            fn64_runtime::TimingRevision::Block => self.budget,
            fn64_runtime::TimingRevision::Issue => 2,
        };
        let cpu = first_in_loop(&Self { budget, ..*self }.boot(&twin, None)).cpu;
        (cpu.gprs[9] as u32).wrapping_sub(cpu.gprs[12] as u32) as i32
    }

    /// IP7 must be pending if and only if Compare was ahead of Count when the
    /// guest wrote it, and Count has reached it since.
    fn check(&self, name: &str) -> i32 {
        let ahead = self.ahead();
        let at = format!(
            "{name}, native {}, {:?}, budget {}, {} ahead of the read, {ahead} of the write",
            self.runner.is_some(),
            self.revision,
            self.budget,
            self.offset
        );
        let guest = self.boot(self.words, self.runner);
        let mut now = first_in_loop(&guest);
        for _ in 0..40 {
            let target = now.cpu.gprs[9] as u32;
            let past = now.count.wrapping_sub(target) as i32;
            let (compare, pending) = with_executor(|e| (e.cp0_compare(), e.cp0_timer_pending()));
            assert_eq!(compare, target, "{at}");
            assert_eq!(pending, ahead > 0 && past >= 0, "{at}, Count {past} past");
            now = guest.step();
        }
        // A small budget ends a slice where native code has no entry.
        if self.budget == 4096 {
            let telemetry = copy_dynamic_mapped_execution_telemetry_v1();
            assert_eq!(
                telemetry.aggregates.is_empty(),
                self.runner.is_some(),
                "{at}"
            );
        }
        ahead
    }
}

/// The first checkpoint in a loop that counts in t3.
fn first_in_loop(guest: &Guest) -> Checkpoint {
    loop {
        let now = guest.step();
        if now.cpu.gprs[T3] != 0 {
            return now;
        }
    }
}

#[test]
fn compare_matches_only_behind_the_instruction_that_writes_it() {
    use fn64_clock_fixtures as code;
    use fn64_runtime::TimingRevision::{Block, Issue};
    let programs: [(&str, &[u32], &[fn64_cpu_runtime::GeneratedBankFn]); 3] = [
        (
            "one block",
            code::COMPARE,
            &[code::compare, code::compare_fixed, code::compare_sparse],
        ),
        // Fixed turns leave a branch with this slot to the dynamic lane.
        (
            "slot",
            code::COMPARE_IN_SLOT,
            &[code::compare_in_slot, code::compare_in_slot_sparse],
        ),
        (
            "second block",
            code::COMPARE_SECOND_BLOCK,
            &[
                code::compare_second_block,
                code::compare_second_block_fixed,
                code::compare_second_block_sparse,
            ],
        ),
    ];
    for revision in [Block, Issue] {
        let mut near = std::collections::BTreeSet::new();
        for (name, words, runners) in programs {
            for runner in std::iter::once(None).chain(runners.iter().copied().map(Some)) {
                for offset in (-5..=8).chain([-1000, -20, 25, 60, 500, 3000]) {
                    for budget in [2, 7, 44, 45, 64, 4096] {
                        near.insert(
                            CompareWriter {
                                words,
                                runner,
                                offset,
                                budget,
                                revision,
                            }
                            .check(name),
                        );
                    }
                }
            }
        }
        assert!((-2..=2).all(|ahead| near.contains(&ahead)), "{near:?}");
    }
}

#[test]
fn interior_cause_is_visible_to_the_polling_guest() {
    use fn64_clock_fixtures as code;
    use fn64_cpu_runtime::GeneratedBankFn;
    use fn64_runtime::TimingRevision::{Block, Issue};
    for (revision, runner) in [
        (Block, None),
        (Block, Some(code::xbracket as GeneratedBankFn)),
        (Block, Some(code::xbracket_sparse)),
        (Block, Some(code::xbracket_fixed)),
        (Issue, None),
    ] {
        for offset in [500, 2_000, 30_000] {
            for budget in [5, 7, 64, 4096] {
                let writer = CompareWriter {
                    words: code::XBRACKET,
                    runner,
                    offset,
                    budget,
                    revision,
                };
                let guest = writer.boot(writer.words, runner);
                if matches!(budget, 7 | 4096) {
                    warm_icache(&[0, 32, 64].map(|i| GuestPc::new(CompareWriter::PC + i)));
                }
                with_executor(|e| e.restore_cp0_clock(0, u32::MAX, false));
                use super::super::runners::stepper::{select, Turns};
                if revision == Issue {
                    guest.step();
                    select(Turns::Steps);
                }
                loop {
                    let now = guest.step();
                    assert!(now.at < 80_000, "{revision:?} {budget} {offset}");
                    let regs = now.cpu.gprs;
                    if regs[16] == 1 {
                        assert_eq!(regs[15], 0, "IP7 before Count reached Compare");
                        assert!(regs[12] >= regs[9]);
                        assert_ne!(regs[10] & 0x8000, 0, "{revision:?} {budget} {offset}");
                        select(Turns::OfTheClock);
                        break;
                    }
                }
            }
        }
    }
}

#[test]
fn interior_cause_survives_count_resets_until_one_acknowledged_interrupt() {
    let handler = 0x8000_0180;
    let guest = Guest::boot(
        &[
            (LOOP_PC, 0x4088_4800), // mtc0 t0,Count
            (LOOP_PC + 4, 0x4080_4800), // mtc0 zero,Count
            (LOOP_PC + 8, 0x4009_6800), // mfc0 t1,Cause
            (LOOP_PC + 12, 0x340a_8001), // ori t2,zero,IM7|IE
            (LOOP_PC + 16, 0x408a_6000), // mtc0 t2,Status
            (LOOP_PC + 20, B_SELF),
            (LOOP_PC + 24, 0),
            (handler, 0x256b_0001), // addiu t3,t3,1
            (handler + 4, 0x4080_5800), // mtc0 zero,Compare
            (handler + 8, 0x4200_0018), // eret
        ],
        LOOP_PC,
        0x1000,
        64,
    );
    warm_icache(&[LOOP_PC, handler].map(GuestPc::new));
    // The entry stub and first MTC0 bring the old Count to Compare.
    with_executor(|e| e.restore_cp0_clock(0, 1, false));
    let end = guest.step_to(512);
    assert_ne!(end.cpu.gprs[9] & 0x8000, 0);
    assert_eq!(end.cpu.gprs[T3], 1);
    assert_eq!(end.cpu.cop0_status & 2, 0);
    assert!(!with_executor(|e| e.cp0_timer_pending()));
}

/// B1: an inert idle batch in the same slice as an MTC0 Count must stop at the
/// Compare match implied by the newly written Count, not the stale old Count.
#[test]
fn an_inert_idle_batch_ends_at_the_compare_after_its_own_slice_writes_count() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    const PC: u32 = 0x8000_2000;
    const MTC0_T0_COUNT: u32 = 0x4088_4800;
    let mut words = vec![0u32; 40];
    words.push(MTC0_T0_COUNT);
    words.extend([0, B_SELF, 0]);
    let code: Vec<_> = (PC..).step_by(4).zip(words.iter().copied()).collect();
    for revision in [Block, Issue] {
        let guest = Guest::boot(&code, PC, 10_000 - 100, 4096);
        super::super::execution::select_clock(revision);
        let lines: Vec<_> = (PC..PC + 4 * words.len() as u32)
            .step_by(32)
            .map(GuestPc::new)
            .collect();
        warm_icache(&lines);
        with_executor(|e| e.restore_cp0_clock(0, 10_000, false));
        let mut now = guest.step();
        while !with_executor(|e| e.cp0_timer_pending()) {
            now = guest.step();
        }
        assert_eq!(
            now.count.wrapping_sub(10_000),
            0,
            "{revision:?}: IP7 fired late at={} count={}",
            now.at,
            now.count
        );
    }
}

/// B2: interior Count reads across later blocks of the slice that wrote Count
/// must retain device stalls since the write and never run backwards.
#[test]
fn count_reads_stay_monotonic_after_stalls_across_blocks_of_the_writing_slice() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    const PC: u32 = 0x8000_2000;
    const MTC0_T0_COUNT: u32 = 0x4088_4800;
    const fn mfc0_count(rt: u32) -> u32 {
        0x4000_4800 | rt << 16
    }
    let mut words = vec![0x3C0D_A404u32, MTC0_T0_COUNT]; // lui t5, 0xa404
    words.extend([0x8DAE_0010; 20]); // 20 device loads
    words.extend([mfc0_count(9), 0x1000_0001, 0]); // b next
    words.extend([mfc0_count(10), 0x1000_0001, 0]);
    words.extend([B_SELF, 0]);
    let code: Vec<_> = (PC..).step_by(4).zip(words.iter().copied()).collect();
    for revision in [Block, Issue] {
        let guest = Guest::boot(&code, PC, 0x1000, 4096);
        super::super::execution::select_clock(revision);
        let lines: Vec<_> = (PC..PC + 4 * words.len() as u32)
            .step_by(32)
            .map(GuestPc::new)
            .collect();
        warm_icache(&lines);
        let mut now = guest.step();
        while now.cpu.gprs[10] == 0 {
            now = guest.step();
        }
        let first = now.cpu.gprs[9] as i64 - 0x1000;
        let second = now.cpu.gprs[10] as i64 - 0x1000;
        assert!(
            first >= 60 && second >= first,
            "{revision:?}: Count regressed across blocks: first=+{first}, second=+{second}"
        );
    }
}

/// B3: native (dense, fixed-turn, sparse) and dynamic lanes must commit the
/// exact same Count and interior samples behind dynamic turns, even when
/// post-write interlocks and cold I-cache lines follow the MTC0 Count.
#[test]
fn native_and_dynamic_commit_the_same_count_behind_dynamic_turns() {
    use fn64_clock_fixtures as code;
    use fn64_cpu_runtime::GeneratedBankFn;
    use fn64_runtime::TimingRevision::Block;
    const BANK_PC: u32 = 0x8000_2000;
    const ENTRY: u32 = 0x8000_3000;
    let fixtures: [(&str, &[u32], [GeneratedBankFn; 3]); 3] = [
        (
            "set_count",
            code::SET_COUNT,
            [
                code::set_count as GeneratedBankFn,
                code::set_count_fixed,
                code::set_count_sparse,
            ],
        ),
        (
            "set_count_post_stalls",
            code::SET_COUNT_POST_STALLS,
            [
                code::set_count_post_stalls as GeneratedBankFn,
                code::set_count_post_stalls_fixed,
                code::set_count_post_stalls_sparse,
            ],
        ),
        (
            "set_count_after_cache",
            code::SET_COUNT_AFTER_CACHE,
            [
                code::set_count_after_cache as GeneratedBankFn,
                code::set_count_after_cache_fixed,
                code::set_count_after_cache_sparse,
            ],
        ),
    ];
    for (name, words, banks) in fixtures {
        for cold in [false, true] {
            for prefix in [0usize, 200, 1000] {
                let mut results = Vec::new();
                for (lane, runner) in [
                    ("dynamic", None),
                    ("dense", Some(banks[0])),
                    ("fixed", Some(banks[1])),
                    ("sparse", Some(banks[2])),
                ] {
                    let mut all: Vec<(u32, u32)> =
                        (BANK_PC..).step_by(4).zip(words.iter().copied()).collect();
                    let mut dynamic = vec![0u32; prefix];
                    dynamic.extend([0x0800_0000 | (BANK_PC & 0x0fff_ffff) >> 2, 0]);
                    all.extend((ENTRY..).step_by(4).zip(dynamic.iter().copied()));
                    let bank =
                        runner.map(|run| (INSTALL_BANK, GuestPc::new(BANK_PC), words.to_vec(), run));
                    let guest = Guest::boot_with_static(&all, ENTRY, 0x1000, 4096, bank);
                    super::super::execution::select_clock(Block);
                    if !cold {
                        let mut pcs: Vec<_> = (ENTRY..ENTRY + 4 * dynamic.len() as u32)
                            .step_by(32)
                            .map(GuestPc::new)
                            .collect();
                        pcs.extend(
                            (BANK_PC..BANK_PC + 4 * (words.len() as u32 + 8))
                                .step_by(32)
                                .map(GuestPc::new),
                        );
                        warm_icache(&pcs);
                    }
                    let end = guest.step();
                    results.push((lane, end.at, end.count, end.cpu.gprs[9], end.cpu.gprs[10]));
                }
                let reference = results[0];
                for &got in &results[1..] {
                    assert_eq!(
                        (got.1, got.2, got.3, got.4),
                        (reference.1, reference.2, reference.3, reference.4),
                        "{name} cold={cold} prefix={prefix}: {}={got:?} vs dynamic={reference:?}",
                        got.0
                    );
                }
            }
        }
    }
}

/// B4: when one slice writes both Count and Compare behind a prefix of earlier
/// turns, Compare must share Count's slice-relative timeline so IP7 stays clear
/// whenever Count never reaches Compare after both writes (in either write
/// order), while still latching when Count genuinely crosses Compare.
#[test]
fn count_and_compare_in_one_slice_behind_prefix_keep_ip7_clear() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    const PC: u32 = 0x8000_2000;
    const MTC0_T0_COUNT: u32 = 0x4088_4800;
    const MTC0_T1_COMPARE: u32 = 0x4089_5800;
    const fn li_t1(value: u32) -> u32 {
        0x2409_0000 | value
    }

    #[derive(Clone, Copy)]
    enum Order {
        CountNopsCompare,
        CountThenCompare,
        CompareThenCount,
        CompareNopsCount,
    }

    let cases = [
        ("count, 20 nops, compare already passed", 100u64, 105u32, Order::CountNopsCompare, false),
        ("count then compare, old count crosses it", 9000, 300, Order::CountThenCompare, false),
        ("compare then count, old count crosses it", 9000, 300, Order::CompareThenCount, false),
        // Positive controls: genuine matches behind a prefix must still latch IP7.
        ("count, 20 nops, compare ahead", 100, 140, Order::CountNopsCompare, true),
        ("compare ahead, 40 nops crosses before count write", 9000, 10, Order::CompareNopsCount, true),
    ];

    for (name, count, compare, order, want_ip7) in cases {
        let prefixes: &[usize] = match order {
            // For CompareNopsCount with Compare=10, prefix=0 starts old Count at 0
            // so the 40 NOPs cross 10 before Count=9000 overwrites it.
            Order::CompareNopsCount => &[0],
            _ => &[0, 40, 200, 1000],
        };
        for &prefix in prefixes {
            for revision in [Block, Issue] {
                let mut words = vec![0u32; prefix];
                words.push(li_t1(compare));
                match order {
                    Order::CountNopsCompare => {
                        words.push(MTC0_T0_COUNT);
                        words.extend([0; 20]);
                        words.push(MTC0_T1_COMPARE);
                    }
                    Order::CountThenCompare => {
                        words.extend([MTC0_T0_COUNT, MTC0_T1_COMPARE]);
                    }
                    Order::CompareThenCount => {
                        words.extend([MTC0_T1_COMPARE, MTC0_T0_COUNT]);
                    }
                    Order::CompareNopsCount => {
                        words.push(MTC0_T1_COMPARE);
                        words.extend([0; 40]);
                        words.push(MTC0_T0_COUNT);
                    }
                }
                words.extend([0, B_SELF, 0]);
                let code: Vec<_> = (PC..).step_by(4).zip(words.iter().copied()).collect();
                let guest = Guest::boot(&code, PC, count, 4096);
                super::super::execution::select_clock(revision);
                let lines: Vec<_> = (PC..PC + 4 * words.len() as u32)
                    .step_by(32)
                    .map(GuestPc::new)
                    .collect();
                warm_icache(&lines);
                with_executor(|e| e.restore_cp0_clock(0, 0x7000_0000, false));
                let mut now = guest.step();
                let mut fired = with_executor(|e| e.cp0_timer_pending());
                while now.at < 6000 && !fired {
                    now = guest.step();
                    fired = with_executor(|e| e.cp0_timer_pending());
                }
                assert_eq!(
                    fired, want_ip7,
                    "{name} | prefix {prefix} {revision:?}: ip7={fired} at={} count={}",
                    now.at, now.count
                );
            }
        }
    }
}

/// A block-clock MTC0 Count after cold-fetch stalls in the same slice must
/// install Count at the MTC0, not at the start of the slice, and a subsequent
/// MTC0 Count + MFC0 Count in later blocks of the same slice must not underflow.
#[test]
fn count_write_does_not_inherit_prior_slice_stalls_or_underflow_across_blocks() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    const MTC0_T0_COUNT: u32 = 0x4088_4800;
    const MFC0_T1_COUNT: u32 = 0x4009_4800;
    const MFC0_T2_COUNT: u32 = 0x400A_4800;
    // Cold uncached-style preamble (40 NOPs across 5 cold I-cache lines = ~245
    // stall cycles), then MTC0 Count <- 0x100, MFC0 t1, Count, NOPs, second
    // MTC0 Count <- 0x100, MFC0 t2, Count, then idle loop.
    let mut words = Vec::new();
    let mut pc = LOOP_PC;
    for _ in 0..40 {
        words.push((pc, 0));
        pc += 4;
    }
    words.push((pc, MTC0_T0_COUNT));
    pc += 4;
    words.push((pc, 0));
    pc += 4;
    words.push((pc, MFC0_T1_COUNT));
    pc += 4;
    for _ in 0..8 {
        words.push((pc, 0));
        pc += 4;
    }
    words.push((pc, MTC0_T0_COUNT));
    pc += 4;
    words.push((pc, 0));
    pc += 4;
    words.push((pc, MFC0_T2_COUNT));
    pc += 4;
    words.push((pc, B_SELF));
    pc += 4;
    words.push((pc, 0));

    for revision in [Block, Issue] {
        let guest = Guest::boot(&words, LOOP_PC, 0x100, 128);
        super::super::execution::select_clock(revision);
        // Leave I-cache cold so the 40-NOP preamble incurs substantial stall cycles.
        let mut snap = guest.step();
        for _ in 0..16 {
            if snap.cpu.gprs[10] != 0 {
                break;
            }
            snap = guest.step();
        }
        assert!(
            (0x100..=0x140).contains(&snap.cpu.gprs[9]),
            "{revision:?}: first MFC0 Count inherited prior stalls: {:#x}",
            snap.cpu.gprs[9]
        );
        assert!(
            (0x100..=0x140).contains(&snap.cpu.gprs[10]),
            "{revision:?}: second MFC0 Count underflowed or inherited stalls: {:#x}",
            snap.cpu.gprs[10]
        );
    }
}

/// The idle loop behind the write is batched up to the match, which has to be
/// one behind the write.
#[test]
fn an_idle_batch_ends_at_the_compare_that_its_own_slice_wrote() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    let mut words = vec![0; 40];
    words.extend([0x4009_4800, 0x0128_4821, 0x4089_5800, 0x400A_6800]);
    words.extend([B_SELF, 0x256B_0001]); // b . / addiu t3,t3,1
    for revision in [Block, Issue] {
        for offset in (-5..=8).chain([25, 500, 100_000]) {
            CompareWriter {
                words: &words,
                runner: None,
                offset,
                budget: 4096,
                revision,
            }
            .check("idle");
        }
    }
}
