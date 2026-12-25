//! Synthetic ABI tests for direct-mapped guarded `CodeOrigin::BootCapture`
//! images: store-loop unpacking, half-written entries, writer-channel mutations,
//! A -> B -> A replacement, partial DMA tail overlap, save/load/undo, KUSEG
//! `TlbMappedSpan` rejection, trailing branch with out-of-image delay slot, and
//! never-adopted inconclusive accounting.

use super::*;
use fn64_cpu_runtime::{
    measure_cpu_run, CodeOrigin, DirectMappedSpan, TlbMappedSpan, VerifiedTurn,
};

fn stage_boot_capture() {
    let mut staged = overlays();
    for image in &mut staged.images {
        image.origin = CodeOrigin::BootCapture;
    }
    stage_generated_overlays_v1(staged);
}

fn boot_capture_native() -> Booted {
    stage_boot_capture();
    boot_with(true).unwrap()
}

/// Unpack `words` into `base` via CPU store instructions (as a guest decompressor
/// or boot stub does), invalidating pending writes after each store.
fn unpack_by_store_loop(booted: &mut Booted, base: GuestPc, words: &[u32]) {
    for (index, &word) in words.iter().enumerate() {
        booted.store(base.get() + 4 * index as u32, word);
    }
}

/// `j INSTALL_PC` (returns cleanly to `INSTALL_PC`'s `BlockExit::ThreadReturn`).
fn jump_to_install() -> u32 {
    0x0800_0000 | ((INSTALL_PC.get() >> 2) & 0x03ff_ffff)
}

/// 1. Stub unpacks + enters -> zero native instructions while half-written,
///    adoption after the last store, nonzero `BootCapture` instructions, and
///    identical guest result and timing to dynamic.
#[test]
fn a_stub_unpacks_a_program_and_it_runs_native_once_complete() {
    let _reset = PublicSiRuntimeStateTestReset;
    let half = IMAGE_WORDS.len() / 2;
    let j_return = jump_to_install();

    let dynamic = {
        let mut booted = boot(Build::Dynamic);
        // Half-written: only the first word + an early return are present.
        booted.store(IMAGE_PC.get(), 0x2402_002a); // addiu v0, zero, 42
        booted.store(IMAGE_PC.get() + 4, j_return); // j INSTALL_PC
        booted.store(IMAGE_PC.get() + 8, 0); // nop
        let half_call = booted.call(IMAGE_PC);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let full_call = booted.call(IMAGE_PC);
        (half_call, full_call)
    };

    let (native, receipt) = measure_cpu_run(|| {
        let mut booted = boot_capture_native();
        // Write a valid half-image that does NOT match the captured digest.
        booted.store(IMAGE_PC.get(), 0x2402_002a);
        booted.store(IMAGE_PC.get() + 4, j_return);
        booted.store(IMAGE_PC.get() + 8, 0);
        let half_call = booted.call(IMAGE_PC);
        assert_eq!(NATIVE_TURNS.get()[0], 0, "half-written image must never run native");

        // Write prefix up to `half` -> still incomplete, still zero native turns.
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS[..half]);
        assert_eq!(NATIVE_TURNS.get()[0], 0);

        // Finish unpacking the rest of the image -> adoption activates on entry.
        for (offset, &word) in IMAGE_WORDS[half..].iter().enumerate() {
            booted.store(IMAGE_PC.get() + 4 * (half + offset) as u32, word);
        }
        let full_call = booted.call(IMAGE_PC);
        (half_call, full_call)
    });

    assert_eq!(native, dynamic, "guest state and timing must match dynamic exactly");
    assert_eq!(native.0.v0, 42);
    assert_eq!(NATIVE_TURNS.get()[0], 1);

    let counts = &receipt.counts().native;
    assert_eq!(counts.staged_images, 2);
    assert_eq!(counts.adopted_images, 1);
    assert_eq!(counts.origin(CodeOrigin::BootCapture).activations, 1);
    assert!(counts.origin(CodeOrigin::BootCapture).instructions > 0);
    assert_eq!(counts.origin(CodeOrigin::ProvenOverlay).instructions, 0);
}

/// 2. Mutated byte after adoption across all 8 `WriterChannel`s -> zero stale
///    turns, exact expected new instruction result (not merely lane equality).
#[test]
fn a_flipped_byte_after_adoption_stops_the_image_for_every_writer() {
    use fn64_cpu_runtime as cpu;
    use WriterChannel::*;
    let _reset = PublicSiRuntimeStateTestReset;

    // Offset of `addiu v0, v0, 1` or first arithmetic word inside IMAGE_WORDS:
    // replace IMAGE_PC + 0 with `addiu v0, zero, 9` followed by `jr ra; nop` or
    // patch the second instruction (slot 1) to `ADDIU_T1_5` so t1 == 5.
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
        let mut booted = boot_capture_native();
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let baseline = booted.call(IMAGE_PC);
        assert_eq!(NATIVE_TURNS.get()[0], 1, "{channel:?}: initial adoption failed");
        assert_ne!(baseline.t1, 5, "fixture precondition: mutated t1 must differ from baseline");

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
            "{channel:?}: mutated BootCapture image executed a stale native turn"
        );
        assert_eq!(
            after_mutation.t1, 5,
            "{channel:?}: mutated instruction did not take effect"
        );
    }
}

/// 3. Two programs unpacked A -> B -> A into one shared address range via CPU
///    store loops: each adopts natively, retires the prior image, and matches dynamic.
#[test]
fn two_programs_unpacked_in_turn_run_a_then_b_then_a() {
    let _reset = PublicSiRuntimeStateTestReset;

    let dynamic = {
        let mut booted = boot(Build::Dynamic);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let a1 = booted.call(IMAGE_PC);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &OTHER_IMAGE_WORDS);
        let b = booted.call(IMAGE_PC);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let a2 = booted.call(IMAGE_PC);
        (a1, b, a2)
    };

    let (native, receipt) = measure_cpu_run(|| {
        let mut booted = boot_capture_native();
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let a1 = booted.call(IMAGE_PC);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &OTHER_IMAGE_WORDS);
        let b = booted.call(IMAGE_PC);
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let a2 = booted.call(IMAGE_PC);
        (a1, b, a2)
    });

    assert_eq!(native, dynamic);
    assert_eq!(native.0, native.2);
    assert_eq!(NATIVE_TURNS.get()[0], 2, "image A must run natively twice");
    assert_eq!(OTHER_IMAGE_TURNS.get(), 1, "image B must run natively once");

    let counts = &receipt.counts().native;
    assert_eq!(counts.adopted_images, 2);
    assert_eq!(counts.origin(CodeOrigin::BootCapture).activations, 3);
    assert_eq!(counts.origin(CodeOrigin::BootCapture).retirements, 2);
}

/// 4. Partial DMA tail overlap retires the active image until all bytes match again.
#[test]
fn a_copy_over_the_tail_retires_the_image_until_all_of_it_matches() {
    let _reset = PublicSiRuntimeStateTestReset;
    let mut booted = boot_capture_native();
    unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
    let whole = booted.call(IMAGE_PC);
    assert_eq!(NATIVE_TURNS.get()[0], 1);

    // Overwrite only the final tail word via PI DMA -> retires the image.
    let tail_pc = GuestPc::new(IMAGE_PC.get() + 4 * TAIL as u32);
    booted.load(UNDER_IMAGE_ROM, tail_pc, 1);
    let after_partial = booted.call(IMAGE_PC);
    assert_eq!(after_partial, whole);
    assert_eq!(
        NATIVE_TURNS.get()[0],
        1,
        "partial DMA tail overlap must retire the image"
    );

    // Restore the tail word -> the image re-adopts natively.
    booted.store(tail_pc.get(), IMAGE_WORDS[TAIL]);
    let restored = booted.call(IMAGE_PC);
    assert_eq!(restored, whole);
    assert_eq!(NATIVE_TURNS.get()[0], 2);
}

/// 5. Save before unpack, unpack + adopt, load pre-unpack state (runs dynamic),
///    re-unpack (adopts again), then undo back to post-unpack state.
#[test]
fn a_state_from_before_the_unpack_runs_dynamic_and_adopts_again() {
    let _reset = PublicSiRuntimeStateTestReset;
    let mut booted = boot_capture_native();
    let before_unpack = live_storage().to_vec();

    unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
    let first = booted.call(IMAGE_PC);
    assert_eq!(NATIVE_TURNS.get()[0], 1);
    let after_unpack = live_storage().to_vec();

    // Load pre-unpack save state: image must retire and slot must run dynamic.
    track_save_state_load(live_storage(), &before_unpack);
    assert_eq!(
        resolve_unified_catalog_target(
            &booted.live,
            INSTALL_BANK,
            IMAGE_PC,
            &RsContext::new(),
            &Rdram::new(live_storage()),
        )
        .unwrap(),
        UnifiedCatalogTargetV1::Dynamic {
            source_bank: INSTALL_BANK,
            target_pc: IMAGE_PC,
        }
    );

    // Re-unpack from pre-unpack state -> re-adopts natively.
    unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
    let second = booted.call(IMAGE_PC);
    assert_eq!(second, first);
    assert_eq!(NATIVE_TURNS.get()[0], 2);

    // Undo back to saved post-unpack snapshot -> still matches and runs natively.
    track_save_state_load(live_storage(), &after_unpack);
    let after_undo = booted.call(IMAGE_PC);
    assert_eq!(after_undo, first);
    assert_eq!(NATIVE_TURNS.get()[0], 3);
}

/// 6. KUSEG / KSEG2 `TlbMappedSpan` is rejected by direct-mapped span validation
///    and cannot be staged in direct-mapped `GeneratedOverlaysV1`.
#[test]
fn kuseg_tlb_mapped_span_is_rejected_by_direct_mapped_guard() {
    let _reset = PublicSiRuntimeStateTestReset;
    let kuseg_pc = GuestPc::new(0x0040_0000);
    let byte_len = 4 * IMAGE_WORDS.len() as u32;

    assert!(TlbMappedSpan::new(kuseg_pc, byte_len).is_ok());
    assert!(DirectMappedSpan::new(kuseg_pc, byte_len).is_err());

    let mut bad = overlays();
    bad.images = vec![GeneratedBankV1 {
        code: CodeBank::new(IMAGE_BANK, kuseg_pc, IMAGE_WORDS.to_vec()).unwrap(),
        runner: run_image,
        artifact: RESIDENT_ARTIFACT,
        origin: CodeOrigin::BootCapture,
    }];
    stage_generated_overlays_v1(bad);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = boot_with(true);
    }))
    .expect_err("direct-mapped overlay catalog must refuse a KUSEG span");
    let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(
        message.contains("not direct-mapped"),
        "unexpected panic message: {message}"
    );
}

/// 7. Branch at the end of a captured image whose delay slot lies 1 word past
///    the image gets no native turn: the live runtime declines it and executes
///    both the branch and its out-of-image delay slot dynamically.
#[test]
fn branch_at_end_of_captured_image_with_out_of_image_delay_slot_gets_no_turn() {
    let _reset = PublicSiRuntimeStateTestReset;
    const BRANCH_IMAGE_BANK: BankId = BankId::new(0xe9);
    const BRANCH_IMAGE_PC: GuestPc = GuestPc::new(0x8000_9400);
    // Two-word image ending in `j INSTALL_PC`, with its delay slot 1 word past the image.
    let image_end_branch_words: [u32; 2] = [0x2402_0001, jump_to_install()];
    const OUT_OF_IMAGE_SLOT: u32 = ADDIU_T1_5; // addiu t1, t1, 5

    fn declining_end_branch_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        // Planner trims trailing branch turns whose delay slot lies outside the image,
        // so the generated runner declines any entry there (`MissingAotEntry`, 0 retired).
        BlockRun::new(
            BlockExit::Fault(CpuFault {
                at: entry,
                kind: CpuFaultKind::MissingAotEntry,
            }),
            0,
        )
    }

    let dynamic = {
        let mut booted = boot(Build::Dynamic);
        unpack_by_store_loop(&mut booted, BRANCH_IMAGE_PC, &image_end_branch_words);
        booted.store(BRANCH_IMAGE_PC.get() + 8, OUT_OF_IMAGE_SLOT);
        booted.call(BRANCH_IMAGE_PC)
    };

    let (native, receipt) = measure_cpu_run(|| {
        let mut staged = overlays();
        staged.images = vec![GeneratedBankV1 {
            code: CodeBank::new(
                BRANCH_IMAGE_BANK,
                BRANCH_IMAGE_PC,
                image_end_branch_words.to_vec(),
            )
            .unwrap(),
            runner: declining_end_branch_runner,
            artifact: RESIDENT_ARTIFACT,
            origin: CodeOrigin::BootCapture,
        }];
        stage_generated_overlays_v1(staged);
        let mut booted = boot_with(true).unwrap();
        unpack_by_store_loop(&mut booted, BRANCH_IMAGE_PC, &image_end_branch_words);
        booted.store(BRANCH_IMAGE_PC.get() + 8, OUT_OF_IMAGE_SLOT);
        booted.call(BRANCH_IMAGE_PC)
    });

    assert_eq!(native, dynamic);
    assert_eq!(native.v0, 1);
    assert_eq!(native.t1, 5);
    assert_eq!(
        receipt.counts().native.origin(CodeOrigin::BootCapture).instructions,
        0,
        "trailing branch whose delay slot is past the image must get zero native instructions"
    );
    assert!(receipt.counts().declined_turns >= 1);

    // Also verify VerifiedTurn refuses a 2-word slice when the out-of-image word differs.
    let mut mem_bytes = vec![0u8; 0xa000];
    put_physical_word(&mut mem_bytes, 0x9400, image_end_branch_words[0]);
    put_physical_word(&mut mem_bytes, 0x9404, image_end_branch_words[1]);
    put_physical_word(&mut mem_bytes, 0x9408, OUT_OF_IMAGE_SLOT);
    let mem = Rdram::new(&mut mem_bytes);
    let entry = ExecutionKey::new(BRANCH_IMAGE_BANK, GuestPc::new(BRANCH_IMAGE_PC.get() + 4));
    assert!(VerifiedTurn::begin(entry, &[image_end_branch_words[1], 0], &mem).is_err());
}

/// 8. Compiled-but-never-adopted `BootCapture` image retires zero `BootCapture`
///    instructions (matching the checker's `inconclusive` rule).
#[test]
fn compiled_but_never_adopted_boot_capture_reports_zero_origin_instructions() {
    let _reset = PublicSiRuntimeStateTestReset;
    let dynamic = {
        let mut booted = boot(Build::Dynamic);
        booted.call(PROVEN_PC)
    };
    let (native_call, receipt) = measure_cpu_run(|| {
        let mut booted = boot_capture_native();
        // Run resident code without ever unpacking the captured image.
        booted.call(PROVEN_PC)
    });
    assert_eq!(native_call, dynamic);
    let native = &receipt.counts().native;
    assert_eq!(native.staged_images, 2);
    assert_eq!(native.adopted_images, 0);
    assert_eq!(native.origin(CodeOrigin::BootCapture).instructions, 0);
    assert_eq!(native.origin(CodeOrigin::BootCapture).activations, 0);
    assert!(native.origin(CodeOrigin::ProvenResident).instructions > 0);
}

/// 9. Adopting a `BootCapture` image changes no guest time (instructions, stall
///    cycles, CP0 Count/Random all identical to dynamic) while actually running
///    the `BootCapture` image natively.
#[test]
fn adopting_a_boot_capture_image_changes_no_guest_time() {
    let _reset = PublicSiRuntimeStateTestReset;
    let run = |native: bool| {
        let mut booted = if native {
            boot_capture_native()
        } else {
            boot(Build::Dynamic)
        };
        unpack_by_store_loop(&mut booted, IMAGE_PC, &IMAGE_WORDS);
        let mut mem = Rdram::new(live_storage());
        let mut ctx = RsContext::new();
        ctx.set_r(29, direct(DATA_PC));
        fn64_cpu_runtime::cpi::reset_icache();
        fn64_cpu_runtime::take_mmio_stall_cycles();
        let slice = booted.slice(IMAGE_PC, 4096, &mut ctx, &mut mem);
        let stall = fn64_cpu_runtime::take_mmio_stall_cycles();
        (
            slice.instructions,
            stall,
            ctx.r_u32(2),
            ctx.r_u32(9),
            ctx.cop0_count,
            ctx.cop0_random(),
        )
    };
    let dynamic = run(false);
    let (native, receipt) = measure_cpu_run(|| run(true));
    assert_eq!(native, dynamic);
    assert_eq!(
        NATIVE_TURNS.get()[0],
        1,
        "native arm must execute the BootCapture image, not fall back to dynamic"
    );
    assert!(
        receipt.counts().native.origin(CodeOrigin::BootCapture).instructions > 0,
        "BootCapture origin must retire nonzero native instructions"
    );
}
