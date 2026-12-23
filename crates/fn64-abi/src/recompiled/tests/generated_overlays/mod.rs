//! Generated overlays under the live dispatcher, against a build without them.
//!
//! The resident bank's proven code, its unproven gap and the overlay image are
//! real emitter output (`emitted.rs`). Each scenario runs in a native build and
//! in a build that leaves the gap and the image to the dynamic lane.

use super::*;

#[allow(unused_variables, unused_mut, unused_labels, unused_parens, clippy::all)]
#[rustfmt::skip]
mod emitted {
    use super::*;
    use fn64_cpu_runtime::RecompContext;
    include!("emitted.rs");
}
use emitted::{GAP_WORDS, IMAGE_WORDS, PROVEN_WORDS};

/// Stands in for the rest of the program: control returns here.
const RETURN_WORD: u32 = 0x2402_0001;
const IMAGE_PC: GuestPc = GuestPc::new(0x8000_9000);
/// Jumps to the second function and retires the image on the way.
const CHAIN_PC: GuestPc = GuestPc::new(0x8000_9020);
const GAP_PC: GuestPc = GuestPc::new(0x8000_91f0);
const PROVEN_PC: GuestPc = GuestPc::new(0x8000_9200);
const DATA_PC: u32 = 0x8000_a000;
const RETURN_ROM: u32 = 0x20;
const IMAGE_ROM: u32 = 0x100;
const RESIDENT_ROM: u32 = 0x180;
/// Another overlay, which loads over the gap and the proven block: it returns
/// 9 from the proven block's address.
const OVER_RESIDENT_ROM: u32 = 0x200;
/// What the cartridge copy leaves where the image loads.
const UNDER_IMAGE_ROM: u32 = 0x240;
const RESIDENT_ARTIFACT: ProgramArtifactIdentity = ProgramArtifactIdentity::new([0xe1; 32]);
const IMAGE_BANK: BankId = BankId::new(0xe2);

const ADDU_T1: u32 = 0x0108_4821;
const ADDIU_T1_5: u32 = 0x2529_0005;
const ADDIU_V0_9: u32 = 0x2402_0009;

thread_local! {
    /// Turns that generated code retired: of the image, the gap and the proven
    /// block.
    static NATIVE_TURNS: Cell<[u32; 3]> = const { Cell::new([0; 3]) };
}

/// No word equals the resident one at its address.
fn over_resident_words() -> [u32; 9] {
    let jump = PROVEN_WORDS[3];
    let mut words = [0x2403_0063; 9];
    words[4..7].copy_from_slice(&[ADDIU_V0_9, jump, ADDIU_T1_5]);
    words
}

fn counted(kind: usize, run: BlockRun) -> BlockRun {
    if run.instructions > 0 {
        let mut turns = NATIVE_TURNS.get();
        turns[kind] += 1;
        NATIVE_TURNS.set(turns);
    }
    run
}

fn run_resident(
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    match entry.pc {
        INSTALL_PC => BlockRun::new(BlockExit::ThreadReturn, 1),
        pc if pc < PROVEN_PC => counted(1, emitted::run_gap(entry, budget, ctx, mem)),
        _ => counted(2, emitted::run_proven(entry, budget, ctx, mem)),
    }
}

fn run_image(
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    counted(0, emitted::run_image(entry, budget, ctx, mem))
}

fn resident_code(gap: bool) -> CodeBank {
    let mut spans = vec![
        fn64_cpu_runtime::CodeSpan::new(INSTALL_BANK, INSTALL_PC, vec![RETURN_WORD]).unwrap(),
        fn64_cpu_runtime::CodeSpan::new(INSTALL_BANK, PROVEN_PC, PROVEN_WORDS.to_vec()).unwrap(),
    ];
    if gap {
        spans.push(
            fn64_cpu_runtime::CodeSpan::new(INSTALL_BANK, GAP_PC, GAP_WORDS.to_vec()).unwrap(),
        );
    }
    CodeBank::from_spans(INSTALL_BANK, spans).unwrap()
}

fn resident_resolver(artifact: ProgramArtifactIdentity) -> CatalogResolverInstallV1 {
    let mut program = BlockProgram::new();
    program
        .register(
            resident_code(false),
            GeneratedBankRunner::new_with_artifact_identity(INSTALL_BANK, run_resident, artifact),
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
            code: resident_code(true),
            runner: run_resident,
            artifact: RESIDENT_ARTIFACT,
        },
        images: vec![GeneratedBankV1 {
            code: CodeBank::new(IMAGE_BANK, IMAGE_PC, IMAGE_WORDS.to_vec()).unwrap(),
            runner: run_image,
            artifact: RESIDENT_ARTIFACT,
        }],
        resident_gaps: vec![GAP_PC.get()..PROVEN_PC.get()],
    });
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Build {
    Native,
    Dynamic,
}

struct Booted {
    live: CanonicalLiveBlockProgramV1,
    /// Guest time of the last PI DMA.
    time: u64,
}

/// What a guest can tell about one call.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Call {
    v0: u32,
    t1: u32,
    instructions: u32,
    stall: u32,
}

fn cartridge() -> Vec<u8> {
    let mut rom = vec![0; 0x400];
    let resident = [&GAP_WORDS[..], &PROVEN_WORDS[..]].concat();
    for (at, words) in [
        (RETURN_ROM, &[RETURN_WORD][..]),
        (IMAGE_ROM, &IMAGE_WORDS[..]),
        (RESIDENT_ROM, &resident[..]),
        (OVER_RESIDENT_ROM, &over_resident_words()[..]),
        (UNDER_IMAGE_ROM, &[0xdead_beef; IMAGE_WORDS.len()][..]),
    ] {
        for (index, word) in words.iter().enumerate() {
            let at = at as usize + index * 4;
            rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
    }
    rom
}

fn boot(build: Build) -> Booted {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    NATIVE_TURNS.set([0; 3]);
    let rom = cartridge();
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

    if build == Build::Native {
        stage();
    }
    let install =
        CatalogGenerationInstallV1::new(resident_resolver(RESIDENT_ARTIFACT), no_generations())
            .unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    let resident_len = 4 * (GAP_WORDS.len() + PROVEN_WORDS.len()) as u32;
    for (rom_start, pc, len) in [
        (RETURN_ROM, INSTALL_PC, 4),
        (RESIDENT_ROM, GAP_PC, resident_len),
        (UNDER_IMAGE_ROM, IMAGE_PC, 4 * IMAGE_WORDS.len() as u32),
    ] {
        bootstrap
            .publish_resident_rom_image(rom_start, pc.get(), len)
            .unwrap();
    }
    let validated = bootstrap.commit().unwrap();
    boot_thread0_validated_catalog_generation_program_with_dynamic_mapped_v1(
        validated,
        install,
        test_boot_context(INSTALL_PC),
        0xe0,
        10,
    )
    .unwrap();
    let mut booted = Booted {
        live: with_host(|host| host.canonical_recompiled_program.clone()).unwrap(),
        time: 0,
    };
    booted.store(DATA_PC, 21);
    booted
}

fn live_storage() -> &'static mut [u8] {
    let (rdram, len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    // SAFETY: the host owns this allocation until the test resets it, the
    // booted coroutine never runs, and no caller keeps the slice.
    unsafe { std::slice::from_raw_parts_mut(rdram, len) }
}

fn direct(va: u32) -> u64 {
    0xffff_ffff_0000_0000 | u64::from(va)
}

impl Booted {
    /// Load `len` words from the cartridge the way a guest does.
    fn load(&mut self, rom: u32, to: GuestPc, len: usize) {
        self.time += 10_000;
        // Acknowledge the previous load.
        assert!(write_raw_mmio(0xffff_ffff_a460_0010, 2));
        assert!(write_raw_mmio(
            0xffff_ffff_a460_0000,
            to.get() & 0x1fff_ffff
        ));
        assert!(write_raw_mmio(0xffff_ffff_a460_0004, 0x1000_0000 | rom));
        assert!(write_raw_mmio(0xffff_ffff_a460_000c, len as u32 * 4 - 1));
        crate::pi::advance_device_time(self.time);
    }

    fn load_image(&mut self) {
        self.load(IMAGE_ROM, IMAGE_PC, IMAGE_WORDS.len());
    }

    /// A store by guest code.
    fn store(&mut self, va: u32, word: u32) {
        let mut mem = Rdram::new(live_storage());
        mem.store_w(direct(va), word);
        self.live.invalidate_pending_physical_writes(&mem);
    }

    fn call(&mut self, pc: GuestPc) -> Call {
        self.call_with_sp(pc, DATA_PC)
    }

    fn call_with_sp(&mut self, pc: GuestPc, sp: u32) -> Call {
        let mut mem = Rdram::new(live_storage());
        let mut ctx = RsContext::new();
        ctx.set_r(29, direct(sp));
        fn64_cpu_runtime::cpi::reset_icache();
        fn64_cpu_runtime::take_mmio_stall_cycles();
        let target =
            resolve_unified_catalog_target(&self.live, INSTALL_BANK, pc, &ctx, &mem).unwrap();
        let run = dispatch_unified_catalog_slice(
            &self.live,
            target,
            InstructionBudget::new(4096).unwrap(),
            &mut ctx,
            &mut mem,
        )
        .unwrap();
        assert_eq!(run.exit, BlockExit::ThreadReturn);
        Call {
            v0: ctx.r_u32(2),
            t1: ctx.r_u32(9),
            instructions: run.instructions,
            stall: fn64_cpu_runtime::take_mmio_stall_cycles(),
        }
    }
}

/// Run `scenario` in both builds. A guest must see the same, and the native
/// build must have run `native` turns of the image, the gap and the proven
/// block.
fn in_both_builds(native: [u32; 3], scenario: impl Fn(&mut Booted) -> Vec<Call>) -> Vec<Call> {
    let _reset = PublicSiRuntimeStateTestReset;
    let dynamic = scenario(&mut boot(Build::Dynamic));
    let [image, gap, _] = NATIVE_TURNS.get();
    assert_eq!([image, gap], [0, 0], "a dynamic build has neither");
    let calls = scenario(&mut boot(Build::Native));
    assert_eq!(calls, dynamic, "native and dynamic builds differ");
    assert_eq!(
        NATIVE_TURNS.get(),
        native,
        "native turns: image, gap, proven block"
    );
    calls
}

const LINE_MISS: u32 = fn64_cpu_runtime::cpi::ICACHE_MISS_CYCLES;

#[test]
fn an_overlay_loaded_by_pi_dma_runs_native_until_a_run_word_changes() {
    let calls = in_both_builds([3, 0, 0], |booted| {
        booted.load_image();
        let mut calls = vec![booted.call(IMAGE_PC)];
        // The second word, the delay slot, then the word before them.
        for (word, patch) in [(1, ADDIU_T1_5), (4, ADDIU_T1_5), (2, ADDIU_V0_9)] {
            booted.store(IMAGE_PC.get() + 4 * word, patch);
            calls.extend([booted.call(IMAGE_PC), booted.call(IMAGE_PC)]);
            // The known miss must not outlive the bytes that caused it.
            booted.load_image();
        }
        calls.push(booted.call(IMAGE_PC));
        booted.load_image();
        calls.push(booted.call(IMAGE_PC));
        calls
    });
    // The load-use interlock is always there.
    let whole = Call {
        v0: 7,
        t1: 42,
        instructions: 6,
        stall: LINE_MISS + 1,
    };
    assert_eq!(calls[0], whole);
    assert_eq!(
        calls[1],
        Call {
            t1: 5,
            stall: LINE_MISS,
            ..whole
        }
    );
    assert_eq!(calls[3], Call { t1: 47, ..whole });
    assert_eq!(calls[5], Call { v0: 9, ..whole });
    assert_eq!(calls[7..], [whole; 2]);
}

#[test]
fn a_turn_that_overwrites_its_image_does_not_chain_into_it() {
    let calls = in_both_builds([1, 0, 0], |booted| {
        booted.load_image();
        vec![booted.call(CHAIN_PC)]
    });
    // The words that run are intact, so only the owner of the second turn tells.
    assert_eq!((calls[0].v0, calls[0].instructions), (8, 6));
}

/// A register store that makes the renderer replace an image word no call runs.
fn store_that_renders(_: u64, _: u32) -> bool {
    track_rdp_renderer_mutation(live_storage(), |live| {
        live[(IMAGE_PC.get() & 0x1fff_ffff) as usize + 4 * 7] ^= 0xff;
    });
    true
}

#[test]
fn a_turn_during_which_a_copy_changes_its_image_does_not_chain_into_it() {
    const REGISTER: u32 = 0xa440_0010;
    let calls = in_both_builds([1, 0, 0], |booted| {
        booted.load_image();
        let hooks = fn64_cpu_runtime::set_mmio_hooks(None, Some(store_that_renders));
        let call = booted.call_with_sp(CHAIN_PC, REGISTER + 0x1000);
        fn64_cpu_runtime::set_mmio_hooks(hooks.0, hooks.1);
        vec![call]
    });
    assert_eq!((calls[0].v0, calls[0].instructions), (8, 6));
}

#[test]
fn a_patched_gap_word_never_splits_a_turn() {
    let calls = in_both_builds([0, 2, 4], |booted| {
        let mut calls = vec![booted.call(GAP_PC)];
        for (word, patch) in [(1, ADDU_T1), (3, ADDU_T1)] {
            booted.store(GAP_PC.get() + 4 * word, patch);
            calls.push(booted.call(GAP_PC));
            booted.store(GAP_PC.get() + 4 * word, GAP_WORDS[word as usize]);
        }
        calls.push(booted.call(GAP_PC));
        calls
    });
    // `lw t0`, then in place of an unrelated word the use of t0: one more.
    assert_eq!(calls[1].stall, calls[0].stall + 1);
    assert_eq!(calls[2].stall, calls[0].stall + 1);
    assert_eq!(calls[3], calls[0]);
}

#[test]
fn an_overlay_over_resident_code_runs_its_own_words_and_the_code_comes_back() {
    let resident_len = GAP_WORDS.len() + PROVEN_WORDS.len();
    let calls = in_both_builds([0, 2, 4], |booted| {
        let mut calls = vec![booted.call(PROVEN_PC), booted.call(GAP_PC)];
        booted.load(OVER_RESIDENT_ROM, GAP_PC, resident_len);
        calls.extend([booted.call(PROVEN_PC), booted.call(GAP_PC)]);
        booted.load(RESIDENT_ROM, GAP_PC, resident_len);
        calls.extend([booted.call(PROVEN_PC), booted.call(GAP_PC)]);
        calls
    });
    // Two native turns of the gap and four of the proven block are the calls
    // around the overlay: while it is loaded, nothing runs natively.
    assert_eq!((calls[0].v0, calls[2].v0, calls[4].v0), (3, 9, 3));
    assert_eq!(calls[4..], calls[..2]);
}

#[test]
fn an_overlay_that_shares_words_with_resident_code_takes_the_dynamic_builds_turns() {
    // The load and its use stay, and the word behind them changes. The proven
    // block runs its first two words natively in either build.
    let calls = in_both_builds([0, 0, 2], |booted| {
        booted.store(PROVEN_PC.get() + 8, ADDIU_V0_9);
        vec![booted.call(PROVEN_PC)]
    });
    assert_eq!((calls[0].v0, calls[0].t1), (9, 43));
}

#[test]
fn writing_data_beside_proven_code_leaves_it_native() {
    let calls = in_both_builds([0, 0, 2], |booted| {
        let before = booted.call(PROVEN_PC);
        // Data in the same page, and an unproven word right before the block.
        booted.store(PROVEN_PC.get() + 0x100, 0x1234_5678);
        booted.store(PROVEN_PC.get() - 4, 0x1234_5678);
        vec![before, booted.call(PROVEN_PC)]
    });
    assert_eq!(calls[0], calls[1]);
    // The refill of one line is 49 cycles, and the load-use interlock is one.
    assert_eq!(calls[0].stall, 50);
}

/// Writes that reach the image without a declaration for its bytes.
fn undeclared_copies() -> [(&'static str, fn(&mut [u8], &[u8])); 3] {
    [
        ("save state", |live, saved| {
            track_save_state_load(live, saved)
        }),
        ("renderer", |live, saved| {
            track_rdp_renderer_mutation(live, |live| live.copy_from_slice(saved))
        }),
        ("RSP", |live, saved| {
            track_rsp_execution_or_hle_mutation(live, |live| live.copy_from_slice(saved));
        }),
    ]
}

#[test]
fn a_restore_or_render_copy_retires_exactly_the_images_it_changed() {
    let _reset = PublicSiRuntimeStateTestReset;
    let unused = 4 * (IMAGE_WORDS.len() - 1);
    let first = (IMAGE_PC.get() & 0x1fff_ffff) as usize;
    for (name, copy) in undeclared_copies() {
        let mut booted = boot(Build::Native);
        booted.load_image();
        let whole = booted.call(IMAGE_PC);
        let intact = live_storage().to_vec();
        let active = |booted: &Booted| {
            let generations = booted.live.generations.as_ref().unwrap();
            let active = generations.borrow().active_generations().len();
            active
        };
        assert_eq!((active(&booted), NATIVE_TURNS.get()[0]), (1, 1), "{name}");

        // Bytes elsewhere change: the image still matches.
        let mut elsewhere = intact.clone();
        elsewhere[first + 0x800] ^= 0xff;
        copy(live_storage(), &elsewhere);
        assert_eq!(active(&booted), 1, "{name}");

        // Only a word no call runs changes. The image is no longer the one that
        // was compiled, so it may not run natively.
        let mut changed = intact.clone();
        changed[first + unused] ^= 0xff;
        copy(live_storage(), &changed);
        assert_eq!(active(&booted), 0, "{name}");
        assert_eq!(booted.call(IMAGE_PC), whole, "{name}");
        assert_eq!(NATIVE_TURNS.get()[0], 1, "{name}");

        // And back, as an undone load does.
        copy(live_storage(), &intact);
        assert_eq!(booted.call(IMAGE_PC), whole, "{name}");
        assert_eq!(NATIVE_TURNS.get()[0], 2, "{name}");
    }
}

#[test]
fn a_restore_brings_back_the_image_of_its_own_time() {
    let _reset = PublicSiRuntimeStateTestReset;
    let mut booted = boot(Build::Native);
    let before_the_load = live_storage().to_vec();
    booted.load_image();
    let whole = booted.call(IMAGE_PC);
    let after_the_load = live_storage().to_vec();

    // Into the time before the load, where resident bytes lie in the slot.
    track_save_state_load(live_storage(), &before_the_load);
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
            target_pc: IMAGE_PC
        }
    );
    // Undo.
    track_save_state_load(live_storage(), &after_the_load);
    assert_eq!(booted.call(IMAGE_PC), whole);
    assert_eq!(NATIVE_TURNS.get()[0], 2);
}

#[test]
fn overlays_do_not_shorten_dynamic_blocks_but_proven_code_does() {
    let _reset = PublicSiRuntimeStateTestReset;
    let mut booted = boot(Build::Native);
    let ends = |booted: &Booted, pc| booted.live.ends_dynamic_block(INSTALL_BANK, pc);
    assert!(!ends(&booted, IMAGE_PC));
    booted.load_image();
    booted.call(IMAGE_PC);
    assert!(!ends(&booted, IMAGE_PC));
    assert!(!ends(&booted, GAP_PC));
    assert!(ends(&booted, PROVEN_PC));
    // A store into the active image asks for no slice boundary.
    let start = IMAGE_PC.get() & 0x1fff_ffff;
    assert_eq!(
        booted.live.resident_backing_intersects(start, start + 4),
        Some(false)
    );
}

#[test]
fn boot_bytes_under_an_image_need_a_publication() {
    let _reset = PublicSiRuntimeStateTestReset;
    let rom = cartridge();
    stage();
    let install =
        CatalogGenerationInstallV1::new(resident_resolver(RESIDENT_ARTIFACT), no_generations())
            .unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    let resident_len = 4 * (GAP_WORDS.len() + PROVEN_WORDS.len()) as u32;
    for (rom_start, pc, len) in [
        (RETURN_ROM, INSTALL_PC, 4),
        (RESIDENT_ROM, GAP_PC, resident_len),
    ] {
        bootstrap
            .publish_resident_rom_image(rom_start, pc.get(), len)
            .unwrap();
    }
    bootstrap.storage[(IMAGE_PC.get() & 0x1fff_ffff) as usize] = 1;
    let refused = bootstrap.commit().err();
    assert!(
        matches!(
            refused,
            Some(BootstrapImportErrorV1::UnrecognizedInitialGenerationImage { .. })
        ),
        "{refused:?}"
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
