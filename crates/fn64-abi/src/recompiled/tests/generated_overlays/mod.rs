//! Generated overlays under the live dispatcher, against a build without them.
//!
//! The resident bank's proven code, its unproven gap and the overlay image are
//! real emitter output (`emitted.rs`). Each scenario runs in a native build and
//! in a build that leaves the gap and the image to the dynamic lane.

use super::*;

mod captured;
#[cfg(feature = "turn-check")]
mod observed_turns;
mod play_observed;
mod turn_writes;

#[allow(unused_variables, unused_mut, unused_labels, unused_parens, clippy::all)]
#[rustfmt::skip]
mod emitted {
    use super::*;
    use fn64_cpu_runtime::RecompContext;
    include!("emitted.rs");
}
/// The driver of a desktop game with one overlay, as fn64-discover writes it,
/// under a shell that only builds the program.
#[allow(unused, clippy::all)]
#[rustfmt::skip]
mod driver {
    use crate as fn64_abi;
    include!("../../../../../../docs/samples/aot-shell-driver.rs");

    mod fn64_shell_play {
        pub use fn64_runtime::TimingRevision;
        pub const ENGINE_REVISION: &[u8] = b"0123abcd";
        pub struct GeneratedProgram {
            pub timing_revision: TimingRevision,
            pub rom_digest: [u8; 32],
            pub code: super::CodeBank,
            pub runner: fn64_cpu_runtime::GeneratedBankFn,
            pub artifact: fn64_cpu_runtime::ProgramArtifactIdentity,
        }
        pub enum NativeCode { Resident, ResidentAndOverlays }
        thread_local! {
            pub static BUILT: std::cell::RefCell<Option<GeneratedProgram>> = const { std::cell::RefCell::new(None) };
        }
        pub fn run_native(_: [u8; 32], _: NativeCode, program: fn() -> GeneratedProgram) {
            BUILT.set(Some(program()));
        }
    }

    pub fn build() -> fn64_shell_play::GeneratedProgram {
        main();
        fn64_shell_play::BUILT.take().unwrap()
    }
}
use crate::recompiled::generated_overlays::SkippedStage;
use crate::recompiled::live_program::FORCE_NATIVE_IMAGE_DISPATCH;
use emitted::{
    CALLED_AT_PAGE_END_WORDS, CALLED_THAT_STORES_WORDS, CALLED_WORDS, GAP_WORDS, IMAGE_WORDS,
    OTHER_IMAGE_WORDS, PROVEN_WORDS,
};

/// Stands in for the rest of the program: control returns here.
const RETURN_WORD: u32 = 0x2402_0001;
const IMAGE_PC: GuestPc = GuestPc::new(0x8000_9000);
/// These jump to the second function: with a store to a page before `sp` in the
/// delay slot, after a load from `sp`, and after a store to a page before `sp`
/// with one to `a0` in the delay slot.
const STORE_CHAIN_PC: GuestPc = GuestPc::new(0x8000_9020);
const LOAD_CHAIN_PC: GuestPc = GuestPc::new(0x8000_9028);
const TWO_STORE_CHAIN_PC: GuestPc = GuestPc::new(0x8000_9034);
/// This jumps into the gap.
const GAP_CHAIN_PC: GuestPc = GuestPc::new(0x8000_9040);
/// The image's last word, which no function runs.
const TAIL: usize = IMAGE_WORDS.len() - 1;
/// A device register.
const REGISTER: u32 = 0xa440_0010;
const GAP_PC: GuestPc = GuestPc::new(0x8000_91f0);
const PROVEN_PC: GuestPc = GuestPc::new(0x8000_9200);
/// Unproven functions behind the last proven block. The first has a branch in
/// the last word of a page, the second stores to `a0`, and the third has a load
/// in the last word of a page.
const CALLED_PC: GuestPc = GuestPc::new(0x8000_aff0);
const CALLED_THAT_STORES_PC: GuestPc = GuestPc::new(0x8000_b100);
const CALLED_AT_PAGE_END_PC: GuestPc = GuestPc::new(0x8000_bff8);
const DATA_PC: u32 = 0x8000_a000;
const THREAD: ThreadId = 0xe0;
const THREAD_HANDLE: u32 = 0x8000_4000;
const RETURN_ROM: u32 = 0x20;
const IMAGE_ROM: u32 = 0x100;
const RESIDENT_ROM: u32 = 0x180;
/// Another overlay, which loads over the gap and the proven block: it returns
/// 9 from the proven block's address.
const OVER_RESIDENT_ROM: u32 = 0x200;
/// What the cartridge copy leaves where the image loads.
const UNDER_IMAGE_ROM: u32 = 0x240;
const CALLED_ROM: u32 = 0x2a0;
const CALLED_AT_PAGE_END_ROM: u32 = 0x2d0;
const CALLED_THAT_STORES_ROM: u32 = 0x2f0;
const RESIDENT_ARTIFACT: ProgramArtifactIdentity = ProgramArtifactIdentity::new([0xe1; 32]);
const IMAGE_BANK: BankId = BankId::new(0xe2);
const OTHER_IMAGE_BANK: BankId = BankId::new(0xe4);

const ADDU_T1: u32 = 0x0108_4821;
const ADDIU_T1_5: u32 = 0x2529_0005;
const ADDIU_V0_9: u32 = 0x2402_0009;

thread_local! {
    /// Turns that generated code retired: of the image, the gap and the proven
    /// block.
    static NATIVE_TURNS: Cell<[u32; 3]> = const { Cell::new([0; 3]) };
    /// The same for the other image.
    static OTHER_IMAGE_TURNS: Cell<u32> = const { Cell::new(0) };
    /// What each native entry of the function that stores retired.
    static STORING_TURNS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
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
        pc if pc >= CALLED_AT_PAGE_END_PC => counted(
            1,
            emitted::run_called_at_page_end(entry, budget, ctx, mem),
        ),
        pc if pc >= CALLED_THAT_STORES_PC => {
            let run = counted(1, emitted::run_called_that_stores(entry, budget, ctx, mem));
            STORING_TURNS.with_borrow_mut(|turns| turns.push(run.instructions));
            run
        }
        pc if pc >= CALLED_PC => counted(1, emitted::run_called(entry, budget, ctx, mem)),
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

fn run_other_image(
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let run = emitted::run_other_image(entry, budget, ctx, mem);
    OTHER_IMAGE_TURNS.set(OTHER_IMAGE_TURNS.get() + u32::from(run.instructions > 0));
    run
}

fn resident_code(gap: bool) -> CodeBank {
    let mut spans = vec![
        fn64_cpu_runtime::CodeSpan::new(INSTALL_BANK, INSTALL_PC, vec![RETURN_WORD]).unwrap(),
        fn64_cpu_runtime::CodeSpan::new(INSTALL_BANK, PROVEN_PC, PROVEN_WORDS.to_vec()).unwrap(),
    ];
    if gap {
        for (pc, words) in [
            (GAP_PC, &GAP_WORDS[..]),
            (CALLED_PC, &CALLED_WORDS[..]),
            (CALLED_THAT_STORES_PC, &CALLED_THAT_STORES_WORDS[..]),
            (CALLED_AT_PAGE_END_PC, &CALLED_AT_PAGE_END_WORDS[..]),
        ] {
            spans
                .push(fn64_cpu_runtime::CodeSpan::new(INSTALL_BANK, pc, words.to_vec()).unwrap());
        }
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
    stage_generated_overlays_v1(overlays());
}

fn overlays() -> GeneratedOverlaysV1 {
    GeneratedOverlaysV1 {
        resident: GeneratedBankV1 {
            code: resident_code(true),
            runner: run_resident,
            artifact: RESIDENT_ARTIFACT,
            origin: fn64_cpu_runtime::CodeOrigin::ProvenResident,
        },
        images: vec![
            GeneratedBankV1 {
                code: CodeBank::new(IMAGE_BANK, IMAGE_PC, IMAGE_WORDS.to_vec()).unwrap(),
                runner: run_image,
                artifact: RESIDENT_ARTIFACT,
                origin: fn64_cpu_runtime::CodeOrigin::ProvenOverlay,
            },
            GeneratedBankV1 {
                code: CodeBank::new(OTHER_IMAGE_BANK, IMAGE_PC, OTHER_IMAGE_WORDS.to_vec())
                    .unwrap(),
                runner: run_other_image,
                artifact: RESIDENT_ARTIFACT,
                origin: fn64_cpu_runtime::CodeOrigin::ProvenOverlay,
            },
        ],
        resident_gaps: vec![
            GAP_PC.get()..PROVEN_PC.get(),
            CALLED_PC.get()..CALLED_PC.get() + 4 * CALLED_WORDS.len() as u32,
            CALLED_THAT_STORES_PC.get()
                ..CALLED_THAT_STORES_PC.get() + 4 * CALLED_THAT_STORES_WORDS.len() as u32,
            CALLED_AT_PAGE_END_PC.get()
                ..CALLED_AT_PAGE_END_PC.get() + 4 * CALLED_AT_PAGE_END_WORDS.len() as u32,
        ],
    }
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
    /// Start every slice with a request that nothing cleared.
    leftover_request: bool,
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
        (CALLED_ROM, &CALLED_WORDS[..]),
        (CALLED_AT_PAGE_END_ROM, &CALLED_AT_PAGE_END_WORDS[..]),
        (CALLED_THAT_STORES_ROM, &CALLED_THAT_STORES_WORDS[..]),
    ] {
        for (index, word) in words.iter().enumerate() {
            let at = at as usize + index * 4;
            rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
    }
    rom
}

fn boot(build: Build) -> Booted {
    if build == Build::Native {
        stage();
    }
    boot_with(true).unwrap()
}

/// Boot with whatever is staged.
fn boot_with(dynamic: bool) -> Result<Booted, BootstrapImportErrorV1> {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    NATIVE_TURNS.set([0; 3]);
    OTHER_IMAGE_TURNS.set(0);
    STORING_TURNS.take();
    let rom = cartridge();
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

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
        (CALLED_ROM, CALLED_PC, 4 * CALLED_WORDS.len() as u32),
        (
            CALLED_THAT_STORES_ROM,
            CALLED_THAT_STORES_PC,
            4 * CALLED_THAT_STORES_WORDS.len() as u32,
        ),
        (
            CALLED_AT_PAGE_END_ROM,
            CALLED_AT_PAGE_END_PC,
            4 * CALLED_AT_PAGE_END_WORDS.len() as u32,
        ),
    ] {
        bootstrap
            .publish_resident_rom_image(rom_start, pc.get(), len)
            .unwrap();
    }
    let validated = bootstrap.commit().unwrap();
    let boot_thread0 = if dynamic {
        boot_thread0_validated_catalog_generation_program_with_dynamic_mapped_v1
    } else {
        boot_thread0_validated_catalog_generation_program_v1
    };
    boot_thread0(
        validated,
        install,
        test_boot_context(INSTALL_PC),
        THREAD,
        10,
    )?;
    let mut booted = Booted {
        live: with_host(|host| host.canonical_recompiled_program.clone()).unwrap(),
        time: 0,
        leftover_request: false,
    };
    booted.store(DATA_PC, 21);
    Ok(booted)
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
        self.call_with(pc, DATA_PC, 0)
    }

    fn call_with(&mut self, pc: GuestPc, sp: u32, a0: u32) -> Call {
        let mut mem = Rdram::new(live_storage());
        let mut ctx = RsContext::new();
        ctx.set_r(29, direct(sp));
        ctx.set_r(4, direct(a0));
        fn64_cpu_runtime::cpi::reset_caches();
        fn64_cpu_runtime::take_mmio_stall_cycles();
        let run = self.slice(pc, 4096, &mut ctx, &mut mem);
        assert_eq!(run.exit, BlockExit::ThreadReturn);
        Call {
            v0: ctx.r_u32(2),
            t1: ctx.r_u32(9),
            instructions: run.instructions,
            stall: fn64_cpu_runtime::take_mmio_stall_cycles(),
        }
    }

    fn slice(
        &self,
        pc: GuestPc,
        budget: u32,
        ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> fn64_cpu_runtime::DispatchRun {
        let target =
            resolve_unified_catalog_target(&self.live, INSTALL_BANK, pc, ctx, mem).unwrap();
        if self.leftover_request {
            fn64_cpu_runtime::request_native_image_lookup();
        }
        let budget = InstructionBudget::new(budget).unwrap();
        dispatch_unified_catalog_slice(&self.live, target, budget, ctx, mem).unwrap()
    }

    fn active_images(&self) -> usize {
        let generations = self.live.generations.as_ref().unwrap().borrow();
        generations.active_generations().len()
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
    let ran = |build, native_dispatcher, leftover_request| {
        let mut booted = boot(build);
        booted.leftover_request = leftover_request;
        FORCE_NATIVE_IMAGE_DISPATCH.set(Some(native_dispatcher));
        let calls = scenario(&mut booted);
        FORCE_NATIVE_IMAGE_DISPATCH.set(None);
        assert_eq!(
            calls, dynamic,
            "{build:?}, native dispatcher {native_dispatcher}, leftover request {leftover_request}"
        );
        NATIVE_TURNS.get()
    };
    // A guest can tell neither which dispatcher runs it nor that a request was
    // left over. The plain one may enter a retired image, whose words match.
    let resident_turns = ran(Build::Dynamic, false, false);
    assert_eq!(ran(Build::Dynamic, true, false), resident_turns);
    assert_eq!(ran(Build::Dynamic, true, true), resident_turns);
    ran(Build::Native, false, false);
    assert_eq!(ran(Build::Native, true, true), native);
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
const DATA_MISS: u32 = fn64_cpu_runtime::cpi::DCACHE_MISS_CYCLES;

#[test]
fn perf_native_overlay_selection_and_revalidation_are_measured() {
    let _reset = PublicSiRuntimeStateTestReset;
    let mut booted = boot(Build::Native);
    booted.load_image();
    crate::record_pump_stages(true);
    let before = crate::task_dispatch::IMAGE_CHECKS.get();
    let _ = booted.call(IMAGE_PC);
    assert_eq!(NATIVE_TURNS.get()[0], 1);
    let selected = crate::task_dispatch::IMAGE_CHECKS.get();
    assert!(selected > before);
    let intact = live_storage().to_vec();
    let (_, copy) = undeclared_copies()[0];
    copy(live_storage(), &intact);
    assert!(crate::task_dispatch::IMAGE_CHECKS.get() > selected);
    crate::record_pump_stages(false);
}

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
        stall: LINE_MISS + DATA_MISS + 1,
    };
    assert_eq!(calls[0], whole);
    assert_eq!(
        calls[1],
        Call {
            t1: 5,
            stall: LINE_MISS + DATA_MISS,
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
        vec![booted.call(STORE_CHAIN_PC)]
    });
    // The words that run are intact, so only the owner of the second turn tells.
    assert_eq!((calls[0].v0, calls[0].instructions), (8, 6));
}

/// Make the renderer replace the image's last word, as a device register access
/// can. No word that runs changes.
fn render_over_the_tail(word: u32) {
    track_rdp_renderer_mutation(live_storage(), |live| {
        let tail = (IMAGE_PC.get() & 0x1fff_ffff) as usize + 4 * TAIL;
        live[tail..tail + 4].copy_from_slice(&word.to_ne_bytes());
    });
}

/// Call `pc` with device registers that act as given.
fn call_with_registers(
    booted: &mut Booted,
    pc: GuestPc,
    [sp, a0]: [u32; 2],
    read: fn(u64) -> Option<u32>,
    write: fn(u64, u32) -> bool,
) -> Call {
    booted.load_image();
    let hooks = fn64_cpu_runtime::set_mmio_hooks(Some(read), Some(write));
    let call = booted.call_with(pc, sp, a0);
    fn64_cpu_runtime::set_mmio_hooks(hooks.0, hooks.1);
    call
}

#[test]
fn renderer_copy_during_an_emitted_load_replaces_the_consumer() {
    let calls = in_both_builds([1, 0, 0], |booted| {
        vec![call_with_registers(
            booted,
            IMAGE_PC,
            [REGISTER, 0],
            |_| {
                track_rdp_renderer_mutation(live_storage(), |bytes| {
                    put_physical_word(bytes, 0x9004, ADDIU_T1_5);
                });
                Some(21)
            },
            |_, _| false,
        )]
    });
    assert_eq!(
        calls[0],
        Call {
            v0: 7,
            t1: 5,
            instructions: 6,
            stall: LINE_MISS,
        }
    );
}

#[test]
fn a_copy_during_a_turn_does_not_let_it_chain_into_the_retired_image() {
    let stored = in_both_builds([1, 0, 0], |booted| {
        let copy = |_: u64, _: u32| {
            render_over_the_tail(0);
            true
        };
        let sp = REGISTER + 0x1000;
        vec![call_with_registers(
            booted,
            STORE_CHAIN_PC,
            [sp, 0],
            |_| None,
            copy,
        )]
    });
    assert_eq!((stored[0].v0, stored[0].instructions), (8, 6));
    let loaded = in_both_builds([1, 0, 0], |booted| {
        let copy = |_: u64| {
            render_over_the_tail(0);
            Some(0)
        };
        vec![call_with_registers(
            booted,
            LOAD_CHAIN_PC,
            [REGISTER, 0],
            copy,
            |_, _| false,
        )]
    });
    assert_eq!((loaded[0].v0, loaded[0].instructions), (8, 7));
}

/// Whatever ends a slice, the store before it is applied and its request gone, so
/// the next slice starts from what memory holds.
#[test]
fn no_slice_ends_with_a_store_into_an_image_still_pending() {
    let _reset = PublicSiRuntimeStateTestReset;
    let over_tail = IMAGE_PC.get() + 4 * TAIL as u32 + 0x1000;
    let returned = |exit: BlockExit| exit == BlockExit::ThreadReturn;
    let faulted = |exit: BlockExit| {
        matches!(
            exit,
            BlockExit::Fault(CpuFault {
                kind: CpuFaultKind::Exception { .. },
                ..
            })
        )
    };
    // The pair behind the store does not fit into a budget of two.
    let out_of_budget = |exit: BlockExit| matches!(exit, BlockExit::Checkpoint(at) if at.pc.get() == TWO_STORE_CHAIN_PC.get() + 4);
    let cases: [(GuestPc, u32, u32, fn(BlockExit) -> bool); 3] = [
        (STORE_CHAIN_PC, 0, 4096, returned),
        (TWO_STORE_CHAIN_PC, DATA_PC + 1, 4096, faulted),
        (TWO_STORE_CHAIN_PC, DATA_PC, 2, out_of_budget),
    ];
    for (pc, a0, budget, ended_by) in cases {
        let mut booted = boot(Build::Native);
        booted.load_image();
        let mut mem = Rdram::new(live_storage());
        let mut ctx = RsContext::new();
        ctx.set_r(29, direct(over_tail));
        ctx.set_r(4, direct(a0));
        let run = booted.slice(pc, budget, &mut ctx, &mut mem);
        assert!(ended_by(run.exit), "{:?}", run.exit);
        assert_eq!(NATIVE_TURNS.get()[0], 1, "{:?}", run.exit);
        assert_eq!(booted.active_images(), 0, "{:?}", run.exit);
        assert!(!booted.live.has_pending_executable_writes());
        assert!(!fn64_cpu_runtime::take_native_image_lookup());
    }
}

/// The store retires the image only once its write is applied, and a copy that
/// touches nothing applies it in the middle of the turn.
#[test]
fn a_nested_commit_does_not_hide_a_store_into_the_running_image() {
    let calls = in_both_builds([1, 0, 0], |booted| {
        let commit = |_: u64, _: u32| {
            track_rdp_renderer_mutation(live_storage(), |_| ());
            true
        };
        let sp = IMAGE_PC.get() + 4 * TAIL as u32 + 0x1000;
        vec![call_with_registers(
            booted,
            TWO_STORE_CHAIN_PC,
            [sp, REGISTER],
            |_| None,
            commit,
        )]
    });
    assert_eq!((calls[0].v0, calls[0].instructions), (8, 7));
}

#[test]
fn the_next_turn_runs_in_the_image_that_a_copy_put_there() {
    let calls = in_both_builds([1, 0, 0], |booted| {
        let copy = |_: u64| {
            render_over_the_tail(OTHER_IMAGE_WORDS[TAIL]);
            Some(0)
        };
        vec![call_with_registers(
            booted,
            LOAD_CHAIN_PC,
            [REGISTER, 0],
            copy,
            |_, _| false,
        )]
    });
    assert_eq!((calls[0].v0, calls[0].instructions), (8, 7));
    assert_eq!(
        OTHER_IMAGE_TURNS.get(),
        1,
        "the second turn has a new owner"
    );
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
fn a_called_function_behind_the_proven_code_takes_the_dynamic_builds_turns() {
    // Two turns each: the branch takes its delay slot along from the next page,
    // and straight code stops at the page boundary.
    let calls = in_both_builds([0, 4, 0], |booted| {
        vec![booted.call(CALLED_PC), booted.call(CALLED_AT_PAGE_END_PC)]
    });
    assert_eq!((calls[0].v0, calls[0].t1, calls[0].instructions), (5, 43, 9));
    assert_eq!((calls[1].v0, calls[1].t1, calls[1].instructions), (9, 42, 6));
    // The first function's first use is in its load's turn. The other two uses
    // are not, so neither books an interlock.
    assert_eq!(calls[0].stall, 2 * LINE_MISS + DATA_MISS + 1);
    assert_eq!(calls[1].stall, 2 * LINE_MISS + DATA_MISS);
}

#[test]
fn a_changed_word_of_a_called_function_runs_as_the_guest_wrote_it() {
    // The turn with the changed word is dynamic, and the other one still native.
    let calls = in_both_builds([0, 4, 0], |booted| {
        let mut calls = vec![booted.call(CALLED_PC)];
        // The delay slot on the next page, then a word of the second turn.
        for (word, patch) in [(4, ADDIU_V0_9), (6, ADDIU_V0_9)] {
            booted.store(CALLED_PC.get() + 4 * word, patch);
            calls.push(booted.call(CALLED_PC));
            booted.store(CALLED_PC.get() + 4 * word, CALLED_WORDS[word as usize]);
        }
        calls
    });
    assert_eq!([calls[0].v0, calls[1].v0, calls[2].v0], [5, 9, 9]);
}

#[test]
fn a_called_function_that_stores_over_its_own_turn_runs_what_it_stored() {
    let calls = in_both_builds([0, 2, 0], |booted| {
        booted.store(DATA_PC, ADDIU_V0_9);
        // To data first, then to the `addiu v0` two words behind the store.
        [DATA_PC + 8, CALLED_THAT_STORES_PC.get() + 12]
            .map(|a0| booted.call_with(CALLED_THAT_STORES_PC, DATA_PC, a0))
            .to_vec()
    });
    assert_eq!((calls[0].v0, calls[1].v0), (11, 9));
    assert_eq!(calls[0].instructions, calls[1].instructions);
    // The whole first turn is native. The second one stops behind its store,
    // and native code refuses the rest.
    let native: Vec<u32> = STORING_TURNS.take();
    assert_eq!(native[..2], [6, 2], "{native:?}");
    assert!(native[2..].iter().all(|&retired| retired == 0));
}

#[test]
fn writing_over_a_called_function_that_never_runs_costs_the_guest_nothing() {
    // A target can be data that decodes. The guest writes it like any data.
    let calls = in_both_builds([0, 0, 2], |booted| {
        let before = booted.call(PROVEN_PC);
        for (word, _) in CALLED_WORDS.iter().enumerate() {
            booted.store(CALLED_PC.get() + 4 * word as u32, 0x1234_5678);
        }
        vec![before, booted.call(PROVEN_PC)]
    });
    assert_eq!(calls[0], calls[1]);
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
    // Two cold lines and one load-use interlock.
    assert_eq!(calls[0].stall, LINE_MISS + DATA_MISS + 1);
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
        let active = Booted::active_images;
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
fn a_declined_resident_turn_keeps_the_dynamic_interlocks() {
    let _reset = PublicSiRuntimeStateTestReset;
    let mut staged = overlays();
    staged.resident.code = staged.resident.code.with_dynamic_turns();
    stage_generated_overlays_v1(staged);
    let mut booted = boot_with(true).unwrap();
    // Replace the first proven word. The refused turn must run the same
    // store/load and load/use pairs as a region with no compiled entries.
    let mut run = |pc: GuestPc| {
        let words = [0xafa0_0004, 0x8fa8_0000, ADDU_T1, PROVEN_WORDS[3], 0];
        for (i, word) in words.into_iter().enumerate() {
            booted.store(pc.get() + i as u32 * 4, word);
        }
        booted.call(pc)
    };
    let dynamic = run(GuestPc::new(0x8000_9400));
    assert_eq!((dynamic.t1, dynamic.instructions), (42, 6));
    assert_eq!(dynamic.stall, LINE_MISS + DATA_MISS + 2);
    assert_eq!(run(PROVEN_PC), dynamic);
    assert_eq!(NATIVE_TURNS.get()[2], 0);
    assert!(booted.live.ends_dynamic_block(INSTALL_BANK, INSTALL_PC));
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
    // Nor does a store into the active image or proven code end a slice, as in a
    // dynamic build.
    for build in [Build::Native, Build::Dynamic] {
        let mut booted = boot(build);
        booted.load_image();
        booted.call(IMAGE_PC);
        for pc in [IMAGE_PC, PROVEN_PC] {
            let store = GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: pc.get() & 0x1fff_ffff,
                len: 4,
            };
            let classify = match build {
                Build::Native => classify_live_write_beside_native_images,
                Build::Dynamic => classify_live_executable_write,
            };
            let ends = classify(store);
            assert_eq!(ends, GuestWriteBoundary::Continue, "{build:?} {pc}");
            assert_eq!(
                fn64_cpu_runtime::take_native_image_lookup(),
                build == Build::Native && pc == IMAGE_PC,
                "{build:?} {pc}"
            );
        }
    }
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
        (CALLED_ROM, CALLED_PC, 4 * CALLED_WORDS.len() as u32),
        (
            CALLED_THAT_STORES_ROM,
            CALLED_THAT_STORES_PC,
            4 * CALLED_THAT_STORES_WORDS.len() as u32,
        ),
        (
            CALLED_AT_PAGE_END_ROM,
            CALLED_AT_PAGE_END_PC,
            4 * CALLED_AT_PAGE_END_WORDS.len() as u32,
        ),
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

/// From the generated `main` to the install, so an overlay that the driver
/// compiles in and then drops on the way does not go unnoticed.
#[test]
fn a_shell_drivers_overlays_are_adopted() {
    let _reset = PublicSiRuntimeStateTestReset;
    let program = driver::build();
    let entry = ExecutionKey::new(program.code.id(), GuestPc::new(0x8000_0400));
    let mut resident = BlockProgram::new();
    let runner = GeneratedBankRunner::new_with_artifact_identity(
        program.code.id(),
        program.runner,
        program.artifact,
    );
    resident.register(program.code, runner).unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(resident, entry, InstructionBudget::new(64).unwrap()).unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe3; 32]),
    );
    let install = CatalogGenerationInstallV1::new(resolver, no_generations()).unwrap();
    assert!(install.resolver.overlays.is_some());
    let adopted = install.generations.generations();
    let shards: Vec<_> = adopted.iter().flat_map(|image| image.shards()).collect();
    let banks: Vec<BankId> = shards.iter().map(|shard| shard.bank()).collect();
    assert_eq!(banks, [BankId::new(2)]);
}

#[test]
fn an_install_that_skips_the_stage_has_a_reason() {
    let _reset = PublicSiRuntimeStateTestReset;
    let reason = |resolver, generations: &BackedPrecompiledGenerationCatalogV1| {
        SkippedStage::of(&overlays(), &resolver, generations)
    };
    let matching = || resident_resolver(RESIDENT_ARTIFACT);
    assert_eq!(reason(matching(), &no_generations()), None);
    let other = resident_resolver(ProgramArtifactIdentity::new([0xee; 32]));
    assert_eq!(
        reason(other, &no_generations()),
        Some(SkippedStage::OtherResidentArtifact)
    );
    stage();
    let install = CatalogGenerationInstallV1::new(matching(), no_generations()).unwrap();
    assert_eq!(
        reason(matching(), &install.generations),
        Some(SkippedStage::InstallHasGenerations)
    );
}

/// A word that stands for a thread-priority routine of a libultra copy, whose
/// running-thread global is `DATA_PC`.
const ROUTINE_WORD: u32 = 0xc800_0000;

struct RoutineRecognizer;

impl DynamicHostBindingRecognizerV1 for RoutineRecognizer {
    fn recognizer_id(&self) -> &'static str {
        "test.overlay-routine-recognizer.v1"
    }

    fn recognize(
        &self,
        input: &DynamicHostBindingScanInputV1<'_>,
    ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
        let at = input.words.iter().position(|&word| word == ROUTINE_WORD);
        let proposal = |index: usize| DynamicHostBindingProposalV1 {
            target_pc: input.va_start + 4 * index as u32,
            shim: AbiHostShimV1::OsGetThreadPri,
            backing_physical_start: input.physical_start + 4 * index as u32,
            backing_physical_end: input.physical_start + 4 * index as u32 + 4,
            auxiliary_backing_ranges: Vec::new(),
            depends_on_targets: Vec::new(),
        };
        Ok(DynamicHostBindingScanOutcomeV1 {
            proposals: at.map(proposal).into_iter().collect(),
            ambiguities: Vec::new(),
            running_thread_global: at.map(|_| DATA_PC),
        })
    }
}

/// The handle that the running thread's global must hold before code of a newly
/// written generation runs, and every scan that looked for it.
fn with_a_running_thread(
    build: Build,
    scenario: impl Fn(&mut Booted) -> Call,
) -> (Call, Vec<GuestPc>) {
    let mut booted = boot(build);
    install_dynamic_host_binding_recognizer_v1(Box::new(RoutineRecognizer));
    with_host(|host| host.thread_handle_vrams.insert(THREAD, THREAD_HANDLE));
    let previous = crate::ACTIVE_THREAD_ID.with(|active| active.replace(Some(THREAD)));
    let call = scenario(&mut booted);
    crate::ACTIVE_THREAD_ID.with(|active| active.set(previous));
    let scans = copy_dynamic_host_binding_evidence_v1().unwrap().scan_events;
    (call, scans.iter().map(|scan| scan.trigger_pc).collect())
}

/// The dynamic lane revalidates host bindings before every block. Native code that
/// replaces such blocks must not run before the same scan, however it is entered:
/// the scan can move the running-thread global.
#[test]
fn native_code_starts_after_the_scan_that_its_dynamic_block_starts_after() {
    let _reset = PublicSiRuntimeStateTestReset;
    // Beside the image and the gap, in lines of the same page.
    const BESIDE_IMAGE: u32 = 0x8000_9080;
    const BESIDE_GAP: u32 = 0x8000_91c0;
    let into_a_loaded_image = |booted: &mut Booted| {
        booted.load_image();
        booted.store(BESIDE_IMAGE, ROUTINE_WORD);
        booted.call(IMAGE_PC)
    };
    let into_a_gap = |booted: &mut Booted| {
        booted.store(BESIDE_GAP, ROUTINE_WORD);
        booted.call(GAP_PC)
    };
    // The image has run, so the dispatcher links its turn to the gap's.
    let from_an_image_into_a_gap = |booted: &mut Booted| {
        booted.load_image();
        booted.call(GAP_CHAIN_PC);
        booted.store(BESIDE_GAP, ROUTINE_WORD);
        booted.call(GAP_CHAIN_PC)
    };
    let scenarios: [(&str, &dyn Fn(&mut Booted) -> Call, u32, usize); 3] = [
        (
            "image",
            &into_a_loaded_image,
            2 * (THREAD_HANDLE & 0x7fff_ffff),
            1,
        ),
        ("gap", &into_a_gap, 2 * (THREAD_HANDLE & 0x7fff_ffff) + 1, 1),
        (
            "image to gap",
            &from_an_image_into_a_gap,
            2 * (THREAD_HANDLE & 0x7fff_ffff) + 1,
            2,
        ),
    ];
    for (name, scenario, t1, scans) in scenarios {
        let dynamic = with_a_running_thread(Build::Dynamic, scenario);
        assert_eq!(
            (dynamic.0.t1, dynamic.1.len()),
            (t1, scans),
            "{name}: {dynamic:?}"
        );
        assert_eq!(NATIVE_TURNS.get()[..2], [0, 0]);
        let native = with_a_running_thread(Build::Native, scenario);
        assert_eq!(native, dynamic, "{name}: native and dynamic builds differ");
        let [image, gap, _] = NATIVE_TURNS.get();
        assert!(image + gap > 0, "{name}: nothing ran natively");
    }
}

/// `GAP_PC` in a clean line, where an earlier scan found one of two candidates
/// for the same host function.
struct AmbiguousGapRecognizer;

impl DynamicHostBindingRecognizerV1 for AmbiguousGapRecognizer {
    fn recognizer_id(&self) -> &'static str {
        "test.overlay-ambiguous-gap-recognizer.v1"
    }

    fn recognize(
        &self,
        _: &DynamicHostBindingScanInputV1<'_>,
    ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
        Ok(DynamicHostBindingScanOutcomeV1 {
            proposals: Vec::new(),
            ambiguities: vec![DynamicHostBindingAmbiguityV1 {
                shim: AbiHostShimV1::OsSpTaskLoad,
                candidates: vec![GAP_PC.get(), GAP_PC.get() + 4],
            }],
            running_thread_global: None,
        })
    }
}

/// The dynamic lane refuses to run an ambiguous candidate as guest code even
/// when no scan is due there. Entered directly or from a linked turn, so does
/// native code.
#[test]
fn native_code_traps_on_an_ambiguous_candidate_in_a_clean_line() {
    let _reset = PublicSiRuntimeStateTestReset;
    for (name, pc) in [("gap", GAP_PC), ("image to gap", GAP_CHAIN_PC)] {
        let traps = |build| {
            let mut booted = boot(build);
            install_dynamic_host_binding_recognizer_v1(Box::new(AmbiguousGapRecognizer));
            booted.load_image();
            // The scan that records the candidates; the gap's line stays clean.
            booted.call(IMAGE_PC);
            let ran = NATIVE_TURNS.get();
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| booted.call(pc)))
                .expect_err("the candidate ran as guest code");
            assert_eq!(
                NATIVE_TURNS.get()[1],
                ran[1],
                "{name}: the gap ran natively"
            );
            let scans = copy_dynamic_host_binding_evidence_v1().unwrap().total_scans;
            (panic.downcast_ref::<String>().cloned().unwrap(), scans)
        };
        let dynamic = traps(Build::Dynamic);
        assert!(
            dynamic.0.contains("reached ambiguous candidate 0x800091F0"),
            "{dynamic:?}"
        );
        assert_eq!(dynamic.1, 1);
        assert_eq!(traps(Build::Native), dynamic, "{name}");
    }
}

/// Whatever an overlay image or a gap declines runs in the dynamic lane, so an
/// install that adopted either does not boot without it. The refusal comes
/// before the boot changes the host.
#[test]
fn adopted_overlays_refuse_to_boot_without_the_dynamic_runtime() {
    let _reset = PublicSiRuntimeStateTestReset;
    let untouched = || {
        with_host(|host| {
            host.canonical_recompiled_program.is_none() && host.runtime_rdram.is_null()
        })
    };
    stage();
    assert_eq!(
        boot_with(false).err(),
        Some(BootstrapImportErrorV1::OverlaysNeedDynamicRuntime)
    );
    assert!(untouched());

    // An entry point that has no error to return.
    stage();
    let install =
        CatalogGenerationInstallV1::new(resident_resolver(RESIDENT_ARTIFACT), no_generations())
            .unwrap();
    let mut rdram = vec![0; bootstrap_test_rdram_len()];
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: the refusal comes before anything keeps the pointer.
        unsafe {
            boot_thread0_catalog_generation_program_v1(
                rdram.as_mut_ptr(),
                rdram.len(),
                install,
                test_boot_context(INSTALL_PC),
                THREAD,
                10,
            )
        }
    }))
    .expect_err("the boot is refused");
    let message = panic.downcast_ref::<String>().unwrap();
    assert!(message.contains("OverlaysNeedDynamicRuntime"), "{message}");
    assert!(untouched());

    assert!(boot_with(false).is_ok(), "nothing is staged");
}

/// A build whose plan found no overlay code stages an empty list. It is a
/// static build like any other.
#[test]
fn an_empty_stage_boots_without_the_dynamic_runtime() {
    let _reset = PublicSiRuntimeStateTestReset;
    let empty = || {
        stage_generated_overlays_v1(GeneratedOverlaysV1 {
            resident: GeneratedBankV1 {
                code: resident_code(false),
                runner: run_resident,
                artifact: RESIDENT_ARTIFACT,
                origin: fn64_cpu_runtime::CodeOrigin::ProvenResident,
            },
            images: Vec::new(),
            resident_gaps: Vec::new(),
        });
    };
    empty();
    assert!(boot_with(false).unwrap().live.install.overlays.is_none());
    // A gap alone does need the runtime.
    let mut gap = overlays();
    gap.images.clear();
    stage_generated_overlays_v1(gap);
    assert_eq!(
        boot_with(false).err(),
        Some(BootstrapImportErrorV1::OverlaysNeedDynamicRuntime)
    );
}

#[test]
fn three_origins_are_counted_apart_and_sum_to_the_total() {
    use fn64_cpu_runtime::{measure_cpu_run, CodeOrigin};
    let _reset = PublicSiRuntimeStateTestReset;
    let dynamic = {
        let mut booted = boot(Build::Dynamic);
        booted.load_image();
        [
            booted.call(IMAGE_PC),
            booted.call(GAP_PC),
            booted.call(PROVEN_PC),
        ]
    };
    let (native_calls, receipt) = measure_cpu_run(|| {
        let mut booted = boot(Build::Native);
        booted.load_image();
        [
            booted.call(IMAGE_PC),
            booted.call(GAP_PC),
            booted.call(PROVEN_PC),
        ]
    });
    assert_eq!(native_calls, dynamic);
    let native = &receipt.counts().native;
    assert_eq!(native.staged_images, 2);
    assert_eq!(native.adopted_images, 1);
    assert!(native.origin(CodeOrigin::ProvenResident).instructions > 0);
    assert!(native.origin(CodeOrigin::ResidentGap).instructions > 0);
    assert!(native.origin(CodeOrigin::ProvenOverlay).instructions > 0);
    assert_eq!(native.origin(CodeOrigin::ProvenOverlay).activations, 1);
    assert_eq!(native.origin(CodeOrigin::BootCapture).instructions, 0);
    assert_eq!(native.origin(CodeOrigin::PlayObserved).instructions, 0);
    assert_eq!(
        native.proven_instructions() + native.guarded_instructions(),
        native.total_instructions()
    );
    assert_eq!(
        native.total_instructions(),
        native.origin(CodeOrigin::ProvenResident).instructions
            + native.origin(CodeOrigin::ResidentGap).instructions
            + native.origin(CodeOrigin::ProvenOverlay).instructions
    );
}

#[test]
fn a_staged_image_that_never_loads_counts_nothing() {
    use fn64_cpu_runtime::{measure_cpu_run, CodeOrigin};
    let _reset = PublicSiRuntimeStateTestReset;
    let dynamic_result = {
        let mut booted = boot(Build::Dynamic);
        booted.call(PROVEN_PC)
    };
    let (native_result, receipt) = measure_cpu_run(|| {
        let mut staged = overlays();
        staged.images.truncate(1);
        staged.images[0].origin = CodeOrigin::BootCapture;
        stage_generated_overlays_v1(staged);
        let mut booted = boot_with(true).unwrap();
        booted.call(PROVEN_PC)
    });
    assert_eq!(native_result, dynamic_result);
    let native = &receipt.counts().native;
    assert_eq!(native.staged_images, 1);
    assert_eq!(native.adopted_images, 0);
    assert_eq!(native.origin(CodeOrigin::BootCapture).instructions, 0);
    assert_eq!(native.origin(CodeOrigin::BootCapture).entries, 0);
    assert_eq!(native.origin(CodeOrigin::BootCapture).activations, 0);
    assert!(native.origin(CodeOrigin::ProvenResident).instructions > 0);
}

#[test]
fn a_turn_that_leaves_on_a_changed_image_counts_its_prefix() {
    use fn64_cpu_runtime::{measure_cpu_run, CodeOrigin};
    let _reset = PublicSiRuntimeStateTestReset;
    let dynamic = {
        let mut booted = boot(Build::Dynamic);
        booted.store(DATA_PC, ADDIU_V0_9);
        booted.call_with(CALLED_THAT_STORES_PC, DATA_PC, CALLED_THAT_STORES_PC.get() + 12)
    };
    let (native_call, receipt) = measure_cpu_run(|| {
        let mut booted = boot(Build::Native);
        booted.store(DATA_PC, ADDIU_V0_9);
        booted.call_with(CALLED_THAT_STORES_PC, DATA_PC, CALLED_THAT_STORES_PC.get() + 12)
    });
    assert_eq!(native_call, dynamic);
    assert_eq!(native_call.v0, 9);
    let native = &receipt.counts().native;
    assert_eq!(native.image_changed_exits, 1);
    assert!(native.origin(CodeOrigin::ResidentGap).instructions >= 2);
    // Only the 1-instruction `INSTALL_PC` return trampoline runs as proven resident.
    assert_eq!(native.origin(CodeOrigin::ProvenResident).instructions, 1);
}
