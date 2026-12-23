use super::*;

const RESIDENT_WORD: u32 = 0x2402_0001;
const OVERLAY_PC: GuestPc = GuestPc::new(0x8000_9000);
const OVERLAY_ROM: u32 = 0x100;
/// `addiu v0, zero, 7`, then a jump to the resident bank and its delay slot.
const OVERLAY_WORDS: [u32; 4] = [
    0x2402_0007,
    0x0800_0000 | (INSTALL_PC.get() >> 2 & 0x03ff_ffff),
    0,
    0,
];
/// Loaded right behind the image but not part of it: the generator ends an image
/// before a branch whose delay slot it does not cover. A jump to the image, with
/// `addiu v1, zero, 3` in its delay slot.
const TAIL_WORDS: [u32; 2] = [
    0x0800_0000 | (OVERLAY_PC.get() >> 2 & 0x03ff_ffff),
    0x2403_0003,
];
const TAIL_PC: GuestPc = GuestPc::new(OVERLAY_PC.get() + OVERLAY_WORDS.len() as u32 * 4);
/// The same delay slot patched to load 5.
const PATCHED_DELAY_WORD: u32 = 0x2403_0005;
/// The same overlay patched to load 9.
const PATCHED_WORD: u32 = 0x2402_0009;
const RESIDENT_ARTIFACT: ProgramArtifactIdentity = ProgramArtifactIdentity::new([0xe1; 32]);
const OVERLAY_BANK: BankId = BankId::new(0xe2);

thread_local! {
    static NATIVE_RUNS: Cell<u32> = const { Cell::new(0) };
}

fn resident_runner(
    _entry: ExecutionKey,
    _budget: InstructionBudget,
    _ctx: &mut RsContext,
    _mem: &mut Rdram<'_>,
) -> BlockRun {
    BlockRun::new(BlockExit::ThreadReturn, 1)
}

/// What the dense emitter produces for [`OVERLAY_WORDS`], live check included.
fn overlay_runner(
    entry: ExecutionKey,
    _budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    assert_eq!(entry.pc, OVERLAY_PC);
    if let Err(miss) = fn64_cpu_runtime::verify_precompiled_instruction_word(
        entry.bank,
        entry.pc,
        OVERLAY_WORDS[0],
        mem,
    ) {
        return BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 0);
    }
    NATIVE_RUNS.with(|runs| runs.set(runs.get() + 1));
    ctx.set_r32(2, 7);
    BlockRun::new(
        BlockExit::ResolveTransfer {
            source_bank: entry.bank,
            target_pc: INSTALL_PC,
        },
        3,
    )
}

fn resident_resolver(artifact: ProgramArtifactIdentity) -> CatalogResolverInstallV1 {
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(INSTALL_BANK, INSTALL_PC, vec![RESIDENT_WORD]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                INSTALL_BANK,
                resident_runner,
                artifact,
            ),
        )
        .unwrap();
    CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(INSTALL_BANK, INSTALL_PC),
            InstructionBudget::new(64).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe3; 32]),
    )
}

fn no_generations() -> BackedPrecompiledGenerationCatalogV1 {
    BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
        .unwrap()
}

fn stage() {
    stage_generated_overlays_v1(GeneratedOverlaysV1 {
        resident: GeneratedBankV1 {
            code: CodeBank::new(INSTALL_BANK, INSTALL_PC, vec![RESIDENT_WORD]).unwrap(),
            runner: resident_runner,
            artifact: RESIDENT_ARTIFACT,
        },
        images: vec![GeneratedBankV1 {
            code: CodeBank::new(OVERLAY_BANK, OVERLAY_PC, OVERLAY_WORDS.to_vec()).unwrap(),
            runner: overlay_runner,
            artifact: RESIDENT_ARTIFACT,
        }],
        resident_entries: Vec::new(),
        resident_gaps: Vec::new(),
    });
}

fn boot_with_overlay() -> CanonicalLiveBlockProgramV1 {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    NATIVE_RUNS.with(|runs| runs.set(0));
    let mut rom = vec![0; 0x200];
    rom[0x20..0x24].copy_from_slice(&RESIDENT_WORD.to_be_bytes());
    for (index, word) in OVERLAY_WORDS.iter().chain(&TAIL_WORDS).enumerate() {
        let at = OVERLAY_ROM as usize + index * 4;
        rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
    }
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

    stage();
    let install =
        CatalogGenerationInstallV1::new(resident_resolver(RESIDENT_ARTIFACT), no_generations())
            .unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    bootstrap
        .publish_resident_rom_image(0x20, INSTALL_PC.get(), 4)
        .unwrap();
    let validated = bootstrap.commit().unwrap();
    boot_thread0_validated_catalog_generation_program_with_dynamic_mapped_v1(
        validated,
        install,
        test_boot_context(INSTALL_PC),
        0xe0,
        10,
    )
    .unwrap();
    with_host(|host| host.canonical_recompiled_program.clone()).unwrap()
}

/// Load the overlay from the cartridge the way a guest does, by guest time
/// `done`.
fn load_overlay_by_pi_dma(done: u64) {
    // Acknowledge the previous load.
    assert!(write_raw_mmio(0xffff_ffff_a460_0010, 2));
    assert!(write_raw_mmio(
        0xffff_ffff_a460_0000,
        OVERLAY_PC.get() & 0x1fff_ffff
    ));
    assert!(write_raw_mmio(
        0xffff_ffff_a460_0004,
        0x1000_0000 | OVERLAY_ROM
    ));
    assert!(write_raw_mmio(
        0xffff_ffff_a460_000c,
        (OVERLAY_WORDS.len() + TAIL_WORDS.len()) as u32 * 4 - 1
    ));
    crate::pi::advance_device_time(done);
    assert_eq!(overlay_word(), OVERLAY_WORDS[0], "the PI DMA did not land");
}

fn overlay_word() -> u32 {
    crate::with_registered_physical_rdram_read(|rdram| {
        rdram.read_u32(RdramAddr::from_offset(OVERLAY_PC.get() & 0x1fff_ffff))
    })
    .unwrap()
}

/// `(v0, instructions charged)` after entering the overlay from the resident
/// bank.
fn enter_overlay(live: &CanonicalLiveBlockProgramV1, patch: Option<u32>) -> (u32, u32) {
    let patch = patch.map(|word| (OVERLAY_PC, word));
    let (ctx, instructions) = enter(live, OVERLAY_PC, patch);
    (ctx.r_u32(2), instructions)
}

/// The registers and the instructions charged after entering `pc` from the
/// resident bank.
fn enter(
    live: &CanonicalLiveBlockProgramV1,
    pc: GuestPc,
    patch: Option<(GuestPc, u32)>,
) -> (RsContext, u32) {
    let (rdram, len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    // SAFETY: the host owns this allocation until the test resets it, and the
    // booted coroutine never runs.
    let mut mem = Rdram::new(unsafe { std::slice::from_raw_parts_mut(rdram, len) });
    let mut ctx = RsContext::new();
    if let Some((at, word)) = patch {
        mem.store_w(0xffff_ffff_0000_0000 | u64::from(at.get()), word);
    }
    live.invalidate_pending_physical_writes(&mem);
    let target = resolve_unified_catalog_target(live, INSTALL_BANK, pc, &ctx, &mem).unwrap();
    let run = dispatch_unified_catalog_slice(
        live,
        target,
        InstructionBudget::new(64).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();
    assert_eq!(run.exit, BlockExit::ThreadReturn);
    (ctx, run.instructions)
}

fn native_runs() -> u32 {
    NATIVE_RUNS.with(Cell::get)
}

#[test]
fn an_overlay_loaded_by_pi_dma_runs_native_until_it_is_modified() {
    let _reset = PublicSiRuntimeStateTestReset;
    let live = boot_with_overlay();

    load_overlay_by_pi_dma(10_000);
    assert_eq!(enter_overlay(&live, None), (7, 4));
    assert_eq!(native_runs(), 1);
    assert!(copy_dynamic_mapped_execution_telemetry_v1()
        .aggregates
        .is_empty());

    // The patched image runs its own code, for the same guest time.
    for _ in 0..2 {
        assert_eq!(enter_overlay(&live, Some(PATCHED_WORD)), (9, 4));
        assert_eq!(native_runs(), 1);
    }
    assert!(!copy_dynamic_mapped_execution_telemetry_v1()
        .aggregates
        .is_empty());

    // The known miss must not outlive the bytes that caused it.
    load_overlay_by_pi_dma(20_000);
    assert_eq!(enter_overlay(&live, None), (7, 4));
    assert_eq!(native_runs(), 2);
}

#[test]
fn a_branch_severed_from_the_image_runs_its_live_delay_slot() {
    let _reset = PublicSiRuntimeStateTestReset;
    let live = boot_with_overlay();
    let delay_slot = GuestPc::new(TAIL_PC.get() + 4);
    // The tail runs dynamically and hands over to the native image, whose own
    // bytes never change here.
    let mut runs = 0;
    let mut enter_tail = |patch, loaded| {
        let (ctx, instructions) = enter(&live, TAIL_PC, patch);
        runs += 1;
        assert_eq!((ctx.r_u32(3), ctx.r_u32(2), instructions), (loaded, 7, 6));
        assert_eq!(native_runs(), runs);
    };

    load_overlay_by_pi_dma(10_000);
    enter_tail(None, 3);
    enter_tail(Some((delay_slot, PATCHED_DELAY_WORD)), 5);
    enter_tail(None, 5);
    load_overlay_by_pi_dma(20_000);
    enter_tail(None, 3);
}

#[test]
fn an_overlay_never_loaded_is_never_entered_natively() {
    let _reset = PublicSiRuntimeStateTestReset;
    let live = boot_with_overlay();
    let jump = OVERLAY_WORDS[1];
    let (rdram, len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    // SAFETY: as in `enter_overlay`.
    let mut mem = Rdram::new(unsafe { std::slice::from_raw_parts_mut(rdram, len) });
    let at = 0xffff_ffff_0000_0000 | u64::from(OVERLAY_PC.get());
    mem.store_w(at + 4, jump);
    assert_eq!(enter_overlay(&live, Some(PATCHED_WORD)), (9, 4));
    assert_eq!(native_runs(), 0);
}

#[test]
fn overlays_do_not_shorten_dynamic_blocks_but_displaced_resident_code_does() {
    let _reset = PublicSiRuntimeStateTestReset;
    let live = boot_with_overlay();
    assert!(!live.ends_dynamic_block(INSTALL_BANK, OVERLAY_PC));
    load_overlay_by_pi_dma(10_000);
    enter_overlay(&live, None);
    assert!(!live.ends_dynamic_block(INSTALL_BANK, OVERLAY_PC));
    assert!(live.ends_dynamic_block(INSTALL_BANK, INSTALL_PC));
    // A store into the active image asks for no slice boundary.
    let start = OVERLAY_PC.get() & 0x1fff_ffff;
    assert_eq!(
        live.resident_backing_intersects(start, start + 4),
        Some(false)
    );
}

#[test]
fn overlays_staged_for_another_program_are_dropped() {
    let _reset = PublicSiRuntimeStateTestReset;
    stage();
    let other = || resident_resolver(ProgramArtifactIdentity::new([0xee; 32]));
    let install = CatalogGenerationInstallV1::new(other(), no_generations()).unwrap();
    assert!(install.generations.generations().is_empty());
    let install =
        CatalogGenerationInstallV1::new(resident_resolver(RESIDENT_ARTIFACT), no_generations())
            .unwrap();
    assert!(install.generations.generations().is_empty());
}
