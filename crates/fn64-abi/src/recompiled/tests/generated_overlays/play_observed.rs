//! Synthetic ABI + runtime tests for Source 5 (`CodeOrigin::PlayObserved`):
//! 1. Observer ON vs OFF adds zero guest-clock or determinism drift across both
//!    dynamic block execution and the issue-clock single-word stepper.
//! 2. `PlayObserved` native pages execute end-to-end (observed -> `ObservedPlanV1`
//!    -> staged `PlayObserved` generation) and match both dynamic blocks and the
//!    single-word stepper bit-for-bit.
//! 3. Self-modifying / overwritten `PlayObserved` pages (across all 8
//!    `WriterChannel`s, partial tail overwrites, A -> B -> A swaps, and >8-version
//!    volatile loops) cleanly retire/fall back without executing stale code.
//! 4. Page-0 (`0x8000_0400..0x8000_1000`) masking under mutating `< 0x0400`
//!    low-memory globals and save-state load/undo isolation.

use super::super::super::execution::boot_thread0_catalog_live_v1;
use super::super::super::runners::stepper::{select as select_turns, Turns};
use super::*;
use fn64_cpu_runtime::{
    measure_cpu_run, CodeOrigin, ObservedAddrSpace, ObservedPlanLimits, ObservedPlanV1,
    MAX_VERSIONS_PER_VA_PAGE, OBSERVED_PAGE0_BYTES, OBSERVED_PAGE0_OFFSET, OBSERVED_PAGE_BYTES,
};

struct ObservedCodeGuard;

impl ObservedCodeGuard {
    fn enabled() -> Self {
        reset_observed_code_recorder();
        set_observed_code_recording_enabled(true);
        Self
    }
}

impl Drop for ObservedCodeGuard {
    fn drop(&mut self) {
        set_observed_code_recording_enabled(false);
        reset_observed_code_recorder();
    }
}

struct StepperGuard;

impl StepperGuard {
    fn steps() -> Self {
        select_turns(Turns::Steps);
        Self
    }
}

impl Drop for StepperGuard {
    fn drop(&mut self) {
        select_turns(Turns::OfTheClock);
    }
}

fn stage_play_observed() {
    let mut staged = overlays();
    for image in &mut staged.images {
        image.origin = CodeOrigin::PlayObserved;
    }
    stage_generated_overlays_v1(staged);
}

fn play_observed_native() -> Booted {
    stage_play_observed();
    boot_with(true).unwrap()
}

fn unpack_by_store_loop(booted: &mut Booted, base: GuestPc, words: &[u32]) {
    for (index, &word) in words.iter().enumerate() {
        booted.store(base.get() + 4 * index as u32, word);
    }
}

fn jump_to_install() -> u32 {
    0x0800_0000 | ((INSTALL_PC.get() >> 2) & 0x03ff_ffff)
}

#[derive(Debug, PartialEq, Eq)]
struct GuestOutcome {
    instructions: u32,
    stall: u32,
    v0: u32,
    t1: u32,
    cop0_count: u32,
    cop0_random: u32,
    rdram_sha256: [u8; 32],
}

fn run_call_detailed(booted: &mut Booted, pc: GuestPc) -> GuestOutcome {
    let mut mem = Rdram::new(live_storage());
    let mut ctx = RsContext::new();
    ctx.set_r(29, direct(DATA_PC));
    fn64_cpu_runtime::cpi::reset_icache();
    fn64_cpu_runtime::take_mmio_stall_cycles();
    let slice = booted.slice(pc, 4096, &mut ctx, &mut mem);
    let stall = fn64_cpu_runtime::take_mmio_stall_cycles();
    let rdram_sha256: [u8; 32] = sha2::Sha256::digest(mem.as_slice()).into();
    GuestOutcome {
        instructions: slice.instructions,
        stall,
        v0: ctx.r_u32(2),
        t1: ctx.r_u32(9),
        cop0_count: ctx.cop0_count,
        cop0_random: ctx.cop0_random(),
        rdram_sha256,
    }
}

/// Execute `IMAGE_PC` through the real issue-clock single-word stepper
/// (`runners::stepper::step`) inside the executor until control reaches
/// `INSTALL_PC`, capturing exact registers, retired instructions, guest time,
/// and RDRAM digest.
fn run_stepper_until_install(observe: bool) -> (GuestOutcome, u64, Option<fn64_cpu_runtime::ObservedCodeSnapshot>) {
    let _obs = observe.then(ObservedCodeGuard::enabled);
    let _steps = StepperGuard::steps();
    let mut booted = boot(Build::Dynamic);
    unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);

    let (rdram_ptr, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    let mut boot_ctx = test_boot_context(IMAGE_PC);
    boot_ctx.gprs[29] = direct(DATA_PC);
    boot_ctx.cp0.registers[12] = 0; // kernel mode, interrupts masked
    fn64_cpu_runtime::cpi::reset_icache();
    fn64_cpu_runtime::take_mmio_stall_cycles();

    // SAFETY: `rdram_ptr` is owned by `HostState` for the duration of this test
    // and outlives the booted coroutine thread.
    unsafe {
        boot_thread0_catalog_live_v1(
            rdram_ptr,
            rdram_len,
            booted.live.clone(),
            ExecutionKey::new(INSTALL_BANK, IMAGE_PC),
            boot_ctx,
            THREAD,
            10,
        );
    }

    let mut reached_install = None;
    for _ in 0..1_000 {
        assert!(crate::run_one_step(), "stepper thread stalled before INSTALL_PC");
        let pub_snap = booted
            .live
            .thread_publications
            .borrow()
            .get(&THREAD)
            .cloned();
        if let Some(CanonicalThreadPublicationV1::Exact(checkpoint)) = pub_snap {
            if matches!(
                checkpoint.pending_exit,
                BlockExit::Checkpoint(key) if key.pc == INSTALL_PC
            ) {
                reached_install = Some(checkpoint);
                break;
            }
        }
    }
    let checkpoint = reached_install.expect("stepper must reach INSTALL_PC");
    let rdram_sha256: [u8; 32] = sha2::Sha256::digest(live_storage()).into();
    let outcome = GuestOutcome {
        instructions: checkpoint.canonical_charged_instructions_at_publication as u32,
        stall: 0,
        v0: checkpoint.cpu.gprs[2] as u32,
        t1: checkpoint.cpu.gprs[9] as u32,
        cop0_count: checkpoint.cpu.cop0_count,
        cop0_random: 0,
        rdram_sha256,
    };
    let sim_time = crate::sim_time();
    let snap = observe.then(take_observed_code);
    (outcome, sim_time, snap)
}

/// (a) Runtime observer adds zero guest-clock or determinism drift across both
///     the dynamic block path AND the single-word stepper path.
#[test]
fn observer_adds_zero_guest_clock_or_determinism_drift() {
    let _reset = PublicSiRuntimeStateTestReset;

    let run_block_lane = |observe: bool| {
        let _obs = observe.then(ObservedCodeGuard::enabled);
        let mut booted = boot(Build::Dynamic);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let first = run_call_detailed(&mut booted, IMAGE_PC);
        let second = run_call_detailed(&mut booted, IMAGE_PC);
        let snap = observe.then(take_observed_code);
        (first, second, snap)
    };

    let (off_1, off_2, _) = run_block_lane(false);
    let (on_1, on_2, snap) = run_block_lane(true);
    assert_eq!(on_1, off_1, "block lane call 1 must match observer-OFF bit-for-bit");
    assert_eq!(on_2, off_2, "block lane call 2 must match observer-OFF bit-for-bit");

    let snap = snap.expect("observer snapshot present");
    assert!(snap.volatile_va_pages.is_empty());
    let observed = snap
        .pages
        .iter()
        .find(|p| p.va_start == (IMAGE_PC.get() & !0xfff))
        .expect("dynamic execution of IMAGE_PC must be recorded");
    assert_eq!(observed.pa_start, IMAGE_PC.get() & 0x1fff_f000);
    assert_eq!(observed.byte_len, OBSERVED_PAGE_BYTES);
    assert_eq!(observed.addr_space, ObservedAddrSpace::DirectKseg0);
    assert!(observed.executed_instructions >= u64::from(on_1.instructions) * 2 - 4);
    assert!(observed.executed_words() >= 4);

    // Also verify zero drift on the single-word issue-clock stepper path.
    let (step_off, time_off, _) = run_stepper_until_install(false);
    let (step_on, time_on, step_snap) = run_stepper_until_install(true);
    assert_eq!(step_on, step_off, "stepper lane must match observer-OFF bit-for-bit");
    assert_eq!(time_on, time_off, "stepper guest clock must match observer-OFF exactly");
    let step_snap = step_snap.unwrap();
    let step_page = step_snap
        .pages
        .iter()
        .find(|p| p.va_start == (IMAGE_PC.get() & !0xfff))
        .expect("stepper lane dynamic execution must be recorded");
    assert!(step_page.executed_instructions > 0);
}

/// (b) End-to-end two-session flow: Session 1 observes dynamic code, builds a
///     validated `ObservedPlanV1` with matching page digest, and Session 2 runs
///     the guarded `CodeOrigin::PlayObserved` native image matching both the
///     dynamic block path AND the single-word stepper bit-for-bit.
#[test]
fn play_observed_native_image_executes_and_matches_stepper_bit_for_bit() {
    let _reset = PublicSiRuntimeStateTestReset;
    let rom_sha = "a".repeat(64);

    // Session 1: dynamic execution with observer enabled records the hot page.
    let (dynamic_outcome, plan) = {
        let _obs = ObservedCodeGuard::enabled();
        let mut booted = boot(Build::Dynamic);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let outcome = run_call_detailed(&mut booted, IMAGE_PC);
        // Execute enough times to exercise the fast path and accumulate hotness.
        for _ in 0..8 {
            let _ = booted.call(IMAGE_PC);
        }
        let snap = take_observed_code();
        let index = snap.to_index(&rom_sha);
        let (plan, _) = ObservedPlanV1::from_index(
            &index,
            ObservedPlanLimits {
                min_page_instructions: 1,
                ..ObservedPlanLimits::default()
            },
        )
        .unwrap();
        plan.validate(&rom_sha).unwrap();
        (outcome, plan)
    };

    assert_eq!(plan.pages.len(), 1);
    assert_eq!(plan.pages[0].va_start, IMAGE_PC.get() & !0xfff);
    assert_eq!(plan.pages[0].pa_start, IMAGE_PC.get() & 0x1fff_f000);
    assert!(!plan.pages[0].multi_version);

    // Reference: real single-word stepper execution of the exact same guest image.
    let (stepper_outcome, _, _) = run_stepper_until_install(false);

    // Session 2: guarded PlayObserved native build adopts and executes natively.
    let (native_outcome, receipt) = measure_cpu_run(|| {
        let mut booted = play_observed_native();
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        run_call_detailed(&mut booted, IMAGE_PC)
    });

    assert_eq!(native_outcome, dynamic_outcome);
    assert_eq!(
        (
            native_outcome.instructions - 1, // excludes synthetic INSTALL_PC ThreadReturn stub
            native_outcome.v0,
            native_outcome.t1,
            native_outcome.rdram_sha256,
        ),
        (
            stepper_outcome.instructions,
            stepper_outcome.v0,
            stepper_outcome.t1,
            stepper_outcome.rdram_sha256,
        ),
        "PlayObserved native execution must match the single-word stepper bit-for-bit"
    );
    assert_eq!(NATIVE_TURNS.get()[0], 1);

    let counts = &receipt.counts().native;
    assert_eq!(counts.staged_images, 2);
    assert_eq!(counts.adopted_images, 1);
    assert_eq!(counts.origin(CodeOrigin::PlayObserved).activations, 1);
    assert!(counts.origin(CodeOrigin::PlayObserved).instructions > 0);
    assert_eq!(counts.origin(CodeOrigin::ProvenOverlay).instructions, 0);
    assert_eq!(counts.origin(CodeOrigin::BootCapture).instructions, 0);
}

/// (c1) Mutating an adopted `PlayObserved` page across all 8 writer channels
///      retires the image with zero stale turns and runs the mutated code.
#[test]
fn overwritten_play_observed_page_falls_back_with_zero_stale_turns() {
    use fn64_cpu_runtime as cpu;
    use WriterChannel::*;
    let _reset = PublicSiRuntimeStateTestReset;

    let target_offset = (IMAGE_PC.get() & 0x1fff_ffff) + 4;

    for channel in [
        CpuInstructionStore,
        PiDma,
        SiDma,
        SpDma,
        RspExecutionOrHleWriteback,
        RdpRenderer,
        HostAbi,
        BootstrapOrImport,
    ] {
        let mut booted = play_observed_native();
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let baseline = booted.call(IMAGE_PC);
        assert_eq!(NATIVE_TURNS.get()[0], 1, "{channel:?}: initial adoption failed");
        assert_ne!(baseline.t1, 5);

        let storage = live_storage();
        let patch = |bytes: &mut [u8]| put_physical_word(bytes, target_offset, ADDIU_T1_5);
        match channel {
            RdpRenderer => track_rdp_renderer_mutation(storage, patch),
            RspExecutionOrHleWriteback => {
                let _ = track_rsp_execution_or_hle_mutation(storage, patch);
            }
            other => {
                patch(storage);
                let notify = match other {
                    CpuInstructionStore => cpu::notify_cpu_instruction_store,
                    PiDma => cpu::notify_pi_dma_write,
                    SiDma => cpu::notify_si_dma_write,
                    SpDma => cpu::notify_sp_dma_write,
                    HostAbi => cpu::notify_host_abi_write,
                    BootstrapOrImport => cpu::notify_bootstrap_or_import_write,
                    RdpRenderer | RspExecutionOrHleWriteback => unreachable!(),
                };
                notify(target_offset, 4);
                let mem = Rdram::new(storage);
                booted.live.invalidate_pending_physical_writes(&mem);
            }
        }

        let after_mutation = booted.call(IMAGE_PC);
        assert_eq!(
            NATIVE_TURNS.get()[0],
            1,
            "{channel:?}: overwritten PlayObserved page executed a stale native turn"
        );
        assert_eq!(
            after_mutation.t1, 5,
            "{channel:?}: mutated instruction did not execute cleanly"
        );
    }
}

/// (c2) Multi-version A -> B -> A replacement and volatile (>8 versions)
///      self-modifying loop suppression.
#[test]
fn volatile_self_modifying_page_is_suppressed_while_a_b_a_slot_tracks_both_versions() {
    let _reset = PublicSiRuntimeStateTestReset;
    let rom_sha = "b".repeat(64);
    let j_return = jump_to_install();

    // 1. Two-version A -> B -> A slot records both versions cleanly (not volatile).
    let (aba_native, aba_dynamic, aba_receipt) = {
        let _obs = ObservedCodeGuard::enabled();
        let mut dyn_booted = boot(Build::Dynamic);
        unpack_by_store_loop(&mut dyn_booted, IMAGE_PC, &IMAGE_WORDS);
        let d_a1 = dyn_booted.call(IMAGE_PC);
        unpack_by_store_loop(&mut dyn_booted, IMAGE_PC, &OTHER_IMAGE_WORDS);
        let d_b = dyn_booted.call(IMAGE_PC);
        unpack_by_store_loop(&mut dyn_booted, IMAGE_PC, &IMAGE_WORDS);
        let d_a2 = dyn_booted.call(IMAGE_PC);

        let snap = take_observed_code();
        assert!(snap.volatile_va_pages.is_empty());
        let versions: Vec<_> = snap
            .pages
            .iter()
            .filter(|p| p.va_start == (IMAGE_PC.get() & !0xfff))
            .collect();
        assert_eq!(versions.len(), 2, "A -> B -> A must deduplicate to exactly 2 versions");
        let index = snap.to_index(&rom_sha);
        let (plan, _) = ObservedPlanV1::from_index(
            &index,
            ObservedPlanLimits {
                min_page_instructions: 1,
                hotness_cutoff_permille: 1_000,
                ..ObservedPlanLimits::default()
            },
        )
        .unwrap();
        assert_eq!(plan.pages.len(), 2);
        assert!(plan.pages.iter().all(|p| p.multi_version));

        let (native, receipt) = measure_cpu_run(|| {
            let mut booted = play_observed_native();
            unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
            let a1 = booted.call(IMAGE_PC);
            unpack_by_store_loop(&mut booted, IMAGE_PC, &OTHER_IMAGE_WORDS);
            let b = booted.call(IMAGE_PC);
            unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
            let a2 = booted.call(IMAGE_PC);
            (a1, b, a2)
        });
        (native, (d_a1, d_b, d_a2), receipt)
    };
    assert_eq!(aba_native, aba_dynamic);
    assert_eq!(NATIVE_TURNS.get()[0], 2);
    assert_eq!(OTHER_IMAGE_TURNS.get(), 1);
    assert_eq!(
        aba_receipt
            .counts()
            .native
            .origin(CodeOrigin::PlayObserved)
            .activations,
        3
    );
    assert_eq!(
        aba_receipt
            .counts()
            .native
            .origin(CodeOrigin::PlayObserved)
            .retirements,
        2
    );

    // 2. Tight self-modifying page (> MAX_VERSIONS_PER_VA_PAGE distinct images)
    //    is marked volatile and excluded from the observed snapshot & plan.
    let _obs = ObservedCodeGuard::enabled();
    let mut booted = boot(Build::Dynamic);
    let smc_pc = GuestPc::new(0x8000_8000);
    for version in 0..=(u32::from(MAX_VERSIONS_PER_VA_PAGE) + 2) {
        let code = [
            0x2402_0000 | (version & 0xffff), // addiu v0, zero, version
            0x2402_0001,                      // addiu v0, zero, 1
            0x2402_0002,                      // addiu v0, zero, 2
            0x2402_0000 | (version & 0xffff), // addiu v0, zero, version
            j_return,
            0,
        ];
        unpack_by_store_loop(&mut booted, smc_pc, &code);
        let res = booted.call(smc_pc);
        assert_eq!(res.v0, version);
    }
    let snap = take_observed_code();
    assert!(
        snap.volatile_va_pages.contains(&0x8000_8000),
        "churning page must be promoted to volatile_va_pages"
    );
    assert!(
        snap.pages.iter().all(|p| p.va_start != 0x8000_8000),
        "volatile page must be excluded from observed snapshot pages"
    );
}

/// (d) Page-0 (`0x8000_0400..0x8000_1000`) masking ignores mutating OS globals
///     below `0x8000_0400`, and save-state load/undo preserves both timelines.
#[test]
fn page0_masks_low_mem_globals_and_save_state_restore_isolates_timelines() {
    let _reset = PublicSiRuntimeStateTestReset;
    let j_return = jump_to_install();

    // 1. Page 0 code at 0x8000_0400 stays single-version despite 12 writes to 0x8000_0300.
    {
        let _obs = ObservedCodeGuard::enabled();
        let mut booted = boot(Build::Dynamic);
        let page0_pc = GuestPc::new(0x8000_0400);
        let code = [
            0x2402_0001,
            0x2402_0002,
            0x2402_0003,
            0x2402_002a,
            j_return,
            0,
        ];
        unpack_by_store_loop(&mut booted, page0_pc, &code);
        for tick in 0..12u32 {
            // Mutate OS global at 0x8000_0300 (inside physical page 0, below 0x0400).
            booted.store(0x8000_0300, 0x1000_0000 + tick);
            let res = booted.call(page0_pc);
            assert_eq!(res.v0, 42);
        }
        let snap = take_observed_code();
        assert!(
            snap.volatile_va_pages.is_empty(),
            "writes below 0x8000_0400 must never mark page 0 volatile"
        );
        let page0: Vec<_> = snap
            .pages
            .iter()
            .filter(|p| p.va_start == 0x8000_0400)
            .collect();
        assert_eq!(page0.len(), 1);
        assert_eq!(page0[0].pa_start, OBSERVED_PAGE0_OFFSET);
        assert_eq!(page0[0].byte_len, OBSERVED_PAGE0_BYTES);
        assert_eq!(page0[0].bytes.len(), OBSERVED_PAGE0_BYTES as usize);
        assert!(page0[0].executions >= 12);
    }

    // 2. Save-state load / undo isolation: trace matches observer-OFF bit-for-bit
    //    and both A and B versions are recorded cleanly across timeline jumps.
    let run_save_load_sequence = |observe: bool| {
        let _obs = observe.then(ObservedCodeGuard::enabled);
        let mut booted = boot(Build::Dynamic);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let a1 = booted.call(IMAGE_PC);
        let state_a = live_storage().to_vec();

        unpack_by_store_loop(&mut booted, IMAGE_PC, &OTHER_IMAGE_WORDS);
        let b1 = booted.call(IMAGE_PC);
        let state_b = live_storage().to_vec();

        track_save_state_load(live_storage(), &state_a);
        let a2 = booted.call(IMAGE_PC);

        track_save_state_load(live_storage(), &state_b);
        let b2 = booted.call(IMAGE_PC);

        let snap = observe.then(take_observed_code);
        ((a1, b1, a2, b2), snap)
    };

    let (off_seq, _) = run_save_load_sequence(false);
    let (on_seq, snap) = run_save_load_sequence(true);
    assert_eq!(on_seq, off_seq, "save-state load/undo must match observer-OFF bit-for-bit");
    let snap = snap.unwrap();
    let versions = snap
        .pages
        .iter()
        .filter(|p| p.va_start == (IMAGE_PC.get() & !0xfff))
        .count();
    assert_eq!(versions, 2);
}
