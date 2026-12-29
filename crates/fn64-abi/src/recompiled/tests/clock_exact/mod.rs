//! #1087. Where and when the guest must see an event, taken from the VR4300
//! manual (UM) or from fn64's modelled cycle, never from what a lane does.
//!
//! The guest's own exception handler records EPC, Cause and registers, so no
//! test depends on where a slice ends. The ignored tests fail until the build
//! step in their name lands. `s1` to `s7` are the steps of #1087's design.
//!
//! fn64's modelled cycle: a word runs one cycle after the word before it, plus
//! its own refill, load-use and multicycle stalls. The entry stub runs at 0.
use super::super::execution::{
    boot_thread0_catalog_live_v1, select_clock, set_catalog_block_program,
};
use super::super::runners::stepper::{select as select_turns, Turns};
use super::*;
use fn64_clock_fixtures as code;
use fn64_cpu_runtime::{cpi, GeneratedBankFn};
use fn64_runtime::{InterruptSource, KernelAuthority, TimingRevision};

/// Cycles from an RCP event to the first cycle that can accept it. No allowed
/// source gives a value (#1118).
const RCP_TO_CPU_DELAY: u64 = 0;
/// UM 4.7, p.114: a pipeline exception stalls two PCycles.
const EXCEPTION_ENTRY_STALL: u32 = 2;
/// fn64's modelled refill of one instruction-cache line.
const REFILL: u64 = cpi::ICACHE_MISS_CYCLES as u64;

const PC: u32 = 0x8000_2000;
const ADDIU_T1: u32 = 0x2529_0001; // addiu t1,t1,1
const STUB_BANK: BankId = BankId::new(0x1087);
const STUB_PC: GuestPc = GuestPc::new(0x8000_6000);
const THREAD: ThreadId = 0x1087;
const RAM: usize = fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
const RECORD: u32 = 0x8000_0400;
const TLB_VECTOR: u32 = 0x8000_0000;
const VECTOR: u32 = 0x8000_0180;
const LOADED: u32 = 5;

const PI: u64 = 0xffff_ffff_a460_0000;
const MI: u64 = 0xffff_ffff_a430_0000;
const VI: u64 = 0xffff_ffff_a440_0000;
const SP_STATUS: u64 = 0xffff_ffff_a404_0010;

const SP_SET_SIG0: u64 = 1 << 10;

const IE: u64 = 1;
const IM_RCP: u64 = 1 << 10;
const IM_TIMER: u64 = 1 << 15;

const T0: usize = 8;
const T1: usize = 9;

thread_local! {
    static ENTRY: Cell<u32> = const { Cell::new(PC) };
    static TURNS_FROM_ENTRY: Cell<Turns> = const { Cell::new(Turns::OfTheClock) };
}

/// On the issue clock a slice of its own, at cycle 0. The turns under test begin
/// behind it.
fn stub(e: ExecutionKey, _: InstructionBudget, _: &mut RsContext, _: &mut Rdram<'_>) -> BlockRun {
    let target_pc = GuestPc::new(ENTRY.with(Cell::get));
    select_turns(TURNS_FROM_ENTRY.get());
    let exit = if cpi::issue_timing() {
        BlockExit::Checkpoint(ExecutionKey::new(e.bank, target_pc))
    } else {
        BlockExit::ResolveTransfer {
            source_bank: e.bank,
            target_pc,
        }
    };
    BlockRun::new(exit, 1)
}

struct Program {
    words: &'static [u32],
    at: u32,
    /// Dense, sparse, fixed turns.
    native: [Option<GeneratedBankFn>; 3],
}

macro_rules! program {
    ($words:ident, $dense:ident, $sparse:ident, $fixed:ident) => {
        Program {
            words: code::$words,
            at: PC,
            native: [Some(code::$dense), Some(code::$sparse), Some(code::$fixed)],
        }
    };
}

/// `words`, then `b self / nop`, for the stepper without a native bank.
fn stepped_words(words: &[u32]) -> Program {
    let words = [words, &[0x1000_ffff, 0]].concat();
    Program {
        words: words.leak(),
        at: PC,
        native: [None; 3],
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lane {
    Dynamic,
    Dense,
    Sparse,
    Fixed,
    /// Every word through the stepper, without and with a native bank.
    Stepped,
    SteppedDense,
}

const STEPPED: &[Lane] = &[Lane::Stepped, Lane::SteppedDense];
const DYNAMIC: &[Lane] = &[Lane::Dynamic];
const NATIVE: &[Lane] = &[Lane::Dense, Lane::Sparse, Lane::Fixed];

/// One test per lane family, since the dynamic lane is fixed a step earlier.
/// An attribute belongs to the native one.
macro_rules! lanes {
    ($(#[$attr:meta])* $dynamic:ident, $native:ident, $check:expr) => {
        #[test]
        fn $dynamic() {
            verify(DYNAMIC, $check);
        }
        #[test]
        $(#[$attr])*
        fn $native() {
            verify(NATIVE, $check);
        }
    };
}

/// The stepper on its own, and every lane, which uses it with spans.
macro_rules! stepped {
    ($name:ident, $check:expr) => {
        #[test]
        fn $name() {
            for lanes in [STEPPED, DYNAMIC, NATIVE] {
                verify(lanes, $check);
            }
        }
    };
}

/// [`stepped!`] for programs without a native bank.
macro_rules! stepped_alone {
    ($name:ident, $check:expr) => {
        #[test]
        fn $name() {
            verify(&[Lane::Stepped, Lane::Dynamic], $check);
        }
    };
}

/// Runs every case before failing, so that one report shows every lane.
fn verify(lanes: &[Lane], check: impl Fn(Lane, &mut Report)) {
    let mut failed = Vec::new();
    for &lane in lanes {
        let mut report = Report::default();
        check(lane, &mut report);
        // A few programs hold nothing that a fixed turn may run.
        assert!(report.cases != 0 || lane == Lane::Fixed);
        if !report.wrong.is_empty() {
            let shown = report.wrong.iter().take(3).cloned().collect::<Vec<_>>().join("\n    ");
            failed.push(format!(
                "{lane:?}: {} of {} cases wrong\n    {shown}",
                report.wrong.len(),
                report.cases
            ));
        }
    }
    assert!(failed.is_empty(), "\n  {}", failed.join("\n  "));
}

#[derive(Default)]
struct Report {
    cases: usize,
    wrong: Vec<String>,
}

impl Report {
    fn finish(self) {
        let shown = &self.wrong[..self.wrong.len().min(6)];
        assert!(shown.is_empty(), "{} wrong: {shown:#?}", self.wrong.len());
    }

    fn check<T: PartialEq + std::fmt::Debug>(&mut self, case: impl std::fmt::Display, seen: T, want: T) {
        self.cases += 1;
        if seen != want {
            self.wrong.push(format!("{case}: saw {seen:x?}, expected {want:x?}"));
        }
    }
}

struct Setup {
    entry: u32,
    budget: u32,
    status: u64,
    mi_mask: u32,
    /// Warm lines counted in program words from the start.
    warm: u32,
    pi_latency: u64,
    /// a1, the word the program stores.
    stored: u64,
    epc: u64,
    host_kernel: bool,
    clock: TimingRevision,
    priority: fn64_runtime::Priority,
    hosts: Vec<(u32, fn64_cpu_runtime::RecompFunc)>,
    /// Enter the native bank at once, and run its first turn dynamically.
    withheld: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            entry: 0,
            budget: 4096,
            status: IE | IM_RCP,
            mi_mask: InterruptSource::Pi.bit(),
            warm: u32::MAX,
            pi_latency: 1,
            stored: 7,
            epc: 0,
            host_kernel: false,
            clock: TimingRevision::Issue,
            priority: 10,
            hosts: Vec::new(),
            withheld: false,
        }
    }
}

/// What the handler saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Taken {
    epc: u32,
    slot: bool,
    code: u32,
    t0: u32,
    t1: u32,
    ra: u32,
}

struct Guest {
    _clock: super::clock_oracle::ClockGuard,
    // Accessed only through the pointer the booted thread also holds.
    ram: *mut [u8],
    withheld: Option<std::rc::Rc<Cell<Option<ExecutionKey>>>>,
}

impl Drop for Guest {
    fn drop(&mut self) {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
        // SAFETY: `boot` leaked this box, and the thread that shared it is gone.
        drop(unsafe { Box::from_raw(self.ram) });
        select_turns(Turns::OfTheClock);
    }
}

impl Guest {
    fn boot(lane: Lane, program: &Program, setup: &Setup) -> Option<Self> {
        let native = match lane {
            Lane::Dynamic | Lane::Stepped => None,
            Lane::Dense | Lane::SteppedDense => Some(program.native[0]?),
            Lane::Sparse => Some(program.native[1]?),
            Lane::Fixed => Some(program.native[2]?),
        };
        let turns = if STEPPED.contains(&lane) {
            Turns::Steps
        } else {
            Turns::OfTheClock
        };
        TURNS_FROM_ENTRY.set(turns);
        select_turns(if setup.withheld { turns } else { Turns::Slices });
        with_executor(|e| {
            *e = if setup.host_kernel {
                fn64_runtime::Executor::new()
            } else {
                fn64_runtime::Executor::new_with_kernel_authority(KernelAuthority::guest_kernel())
            };
        });
        with_host(|host| *host = crate::HostState::default());
        cpi::reset_caches();
        fn64_cpu_runtime::take_mmio_stall_cycles();
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], setup.pi_latency);
        // Before boot: the thread resumes with the mask it was created under.
        crate::pi::set_mi_interrupt_mask(setup.mi_mask);
        ENTRY.with(|slot| slot.set(program.at + 4 * setup.entry));
        let mut guest = Self {
            _clock: super::clock_oracle::ClockGuard::capture(),
            ram: Box::into_raw(vec![0u8; RAM].into_boxed_slice()),
            withheld: None,
        };
        for (i, &word) in program.words.iter().enumerate() {
            guest.put(program.at + 4 * i as u32, word);
        }
        // mfc0 k0,Count / lui k1,0x8000 / sw k0,0x400(k1), then the same for
        // EPC, Cause, t0, t1, ra and t2. The last store is a nonzero marker.
        let handler = [
            0x401a_4800, 0x3c1b_8000, 0xaf7a_0400, 0x401a_7000, 0xaf7a_0404, 0x401a_6800,
            0xaf7a_0408, 0xaf68_040c, 0xaf69_0410, 0xaf7f_0414, 0xaf6a_0418, 0xaf7b_041c,
            0x1000_ffff, 0,
        ];
        for vector in [TLB_VECTOR, VECTOR] {
            for (i, word) in handler.into_iter().enumerate() {
                guest.put(vector + 4 * i as u32, word);
            }
        }
        guest.put(0x8000_4000, LOADED);

        let mut blocks = BlockProgram::new();
        let banks = std::iter::once((STUB_BANK, STUB_PC, vec![0], stub as GeneratedBankFn)).chain(
            native.map(|run| (INSTALL_BANK, GuestPc::new(program.at), program.words.to_vec(), run)),
        );
        for (bank, pc, words, run) in banks {
            blocks
                .register(
                    CodeBank::new(bank, pc, words).unwrap(),
                    GeneratedBankRunner::new_with_artifact_identity(
                        bank,
                        run,
                        ProgramArtifactIdentity::new([0x87; 32]),
                    ),
                )
                .unwrap();
        }
        let start = if setup.withheld {
            ExecutionKey::new(INSTALL_BANK, GuestPc::new(program.at))
        } else {
            ExecutionKey::new(STUB_BANK, STUB_PC)
        };
        let install = CatalogResolverInstallV1::new(
            CatalogBlockProgramV1::new(
                blocks,
                start,
                InstructionBudget::new(setup.budget).unwrap(),
            )
            .unwrap(),
            HostFunctionCatalogV1::new(setup.hosts.clone()).unwrap(),
            ProgramArtifactIdentity::new([0x10; 32]),
        );
        let mut context = test_boot_context(start.pc);
        context.cp0.registers[12] = setup.status;
        context.cp0.registers[14] = setup.epc;
        for (register, value) in [
            (4, PI),
            (5, setup.stored),
            (6, MI),
            (7, VI),
            (15, 0x1000),
            (16, 0xffff_ffff_b000_0000),
            (17, 0xffff_ffff_a404_0000),
            (29, 0xffff_ffff_8000_4000),
            (T0, 0),
            (T1, 0),
        ] {
            context.gprs[register] = value;
        }
        let ram = guest.ram.cast();
        if setup.withheld {
            let live = set_catalog_block_program(install, RAM);
            live.enable_dynamic_mapped_execution_with_exact_static_key_withheld(start);
            guest.withheld = Some(live.dynamic_withheld_static_key.clone());
            // SAFETY: the allocation outlives the thread; see `Drop`.
            unsafe {
                boot_thread0_catalog_live_v1(
                    ram,
                    RAM,
                    live,
                    start,
                    context,
                    THREAD,
                    setup.priority,
                );
            }
        } else {
            // SAFETY: as above.
            unsafe {
                boot_thread0_catalog_program_with_dynamic_mapped_v1(
                    ram,
                    RAM,
                    install,
                    context,
                    THREAD,
                    setup.priority,
                );
            }
        }
        select_clock(setup.clock);
        with_executor(|e| e.restore_cp0_clock(0, u32::MAX, false));
        let words = setup.warm.min(program.words.len() as u32);
        let code = (0..words).map(|i| program.at + 4 * i);
        let vectors = [TLB_VECTOR, VECTOR].into_iter().flat_map(|v| (0..14).map(move |i| v + 4 * i));
        warm_icache(&code.chain(vectors).map(GuestPc::new).collect::<Vec<_>>());
        assert_eq!(crate::sim_time(), 0);
        Some(guest)
    }

    fn word(&self, pc: u32) -> *mut u32 {
        let offset = (pc & 0x1fff_ffff) as usize;
        assert!(offset < RAM);
        // SAFETY: in bounds of the live allocation.
        unsafe { self.ram.cast::<u8>().add(offset).cast() }
    }

    /// Store a guest word between steps, while no coroutine is running.
    fn put(&self, pc: u32, word: u32) {
        // SAFETY: nothing else holds a reference between steps.
        unsafe { self.word(pc).write(word) };
    }

    fn get(&self, pc: u32) -> u32 {
        // SAFETY: nothing else holds a reference between steps.
        unsafe { self.word(pc).read() }
    }

    fn step_to_pc(&self, pc: u32) -> [u64; 32] {
        for _ in 0..64 {
            assert!(crate::run_one_step());
            if let Some((cpu, BlockExit::Checkpoint(next))) = crate::save_state::parked_cpu() {
                if next.pc.get() == pc {
                    return cpu.gprs;
                }
            }
        }
        panic!("no checkpoint at {pc:#x}");
    }

    /// A raw PI DMA that completes `pi_latency` cycles after its start.
    fn arm_pi(&self) {
        self.aim_pi();
        assert!(crate::pi::write_raw_mmio_word(PI + 0xc, 7));
    }

    fn aim_pi(&self) {
        assert!(crate::pi::write_raw_mmio_word(PI, 0x5000));
        assert!(crate::pi::write_raw_mmio_word(PI + 4, 0x1000_0000));
    }

    fn arm_compare(&self, cycle: u64) {
        assert_eq!(cycle % 2, 0, "Count steps every second cycle");
        with_executor(|e| e.write_cp0_compare((cycle / 2) as u32));
    }

    fn run_to_handler(&self) -> bool {
        // Counted in steps: one idle batch can cross any span of guest time.
        for _ in 0..10_000 {
            if self.get(RECORD + 0x1c) != 0 {
                return true;
            }
            assert!(crate::run_one_step());
        }
        false
    }

    fn taken(&self) -> Option<Taken> {
        self.run_to_handler().then(|| {
            let cause = self.get(RECORD + 8);
            Taken {
                epc: self.get(RECORD + 4),
                slot: cause >> 31 != 0,
                code: cause >> 2 & 31,
                t0: self.get(RECORD + 0xc),
                t1: self.get(RECORD + 0x10),
                ra: self.get(RECORD + 0x14),
            }
        })
    }

    fn run_to(&self, end: u64) {
        while crate::sim_time() < end {
            assert!(crate::run_one_step());
        }
    }
}

/// One word on the path the guest takes, before it runs.
#[derive(Clone, Copy, Debug)]
struct Word {
    /// The cycle its effects happen, after its own stalls.
    run: u64,
    /// Taken here, an interrupt leaves this.
    taken: Taken,
    annulled: bool,
}

/// Scalar walk of the fixture subset. Costs: UM 4.6.4 and Table 3-12 (MULT,
/// four extra cycles), UM 4.6.5 (load-use, one).
fn walk(program: &Program, entry: u32) -> Vec<Word> {
    let (mut t0, mut t1, mut ra) = (0, 0, THREAD_RETURN_SENTINEL);
    let (mut index, mut next_run, mut loaded) = (entry, 1, None);
    let mut slot: Option<(u32, u32, bool)> = None;
    let mut path = Vec::new();
    while path.len() < 80 {
        let word = program.words[index as usize];
        let (op, rs, rt) = (word >> 26, word >> 21 & 31, word >> 16 & 31);
        let pc = program.at + 4 * index;
        let annulled = matches!(slot, Some((_, _, true)));
        let stall = if annulled {
            0
        } else {
            u64::from(loaded.is_some_and(|r| r == rs || r == rt)) + if word == 0x18 { 4 } else { 0 }
        };
        let run = next_run + stall;
        let taken = Taken {
            epc: slot.map_or(pc, |(branch, ..)| branch),
            slot: slot.is_some(),
            code: 0,
            t0,
            t1,
            ra,
        };
        path.push(Word { run, taken, annulled });
        next_run = run + 1;
        loaded = None;
        // A branch's slot, and its offset and link count from there.
        let behind = slot.map_or(index + 1, |(_, target, _)| target);
        let mut branch = None;
        if !annulled {
            match (op, word) {
                (_, 0 | 0x18) => {}
                (35, _) => {
                    // XLOAD and XMIXED each contain a single cold LW. Its
                    // transfer holds the CPU until the consumer can issue.
                    assert_eq!(word, 0x8fa8_0000);
                    next_run += 45;
                    t0 = LOADED;
                    loaded = Some(rt);
                }
                (0, 0x0108_4821) => t1 = t0 + t0,
                (9, _) => t1 += 1,
                (4, _) => {
                    let target = behind.wrapping_add_signed(i32::from(word as u16 as i16));
                    branch = Some((pc, target, false));
                }
                (21, _) => branch = Some((pc, behind + 1, true)), // never taken here
                (3, _) => {
                    ra = program.at + 4 * (behind + 1);
                    branch = Some((pc, ((word & 0x03ff_ffff) << 2 | 0x8000_0000).wrapping_sub(program.at) / 4, false));
                }
                _ => panic!("the walk does not model {word:#010x}"),
            }
        }
        index = behind;
        slot = branch;
    }
    path
}

/// An interrupt is taken at the first word that runs at or after `due`: UM
/// 4.7.1 (accepted after a run cycle, every stage but WB aborted), Figs. 4-15
/// and 4-16 for a stall, UM 6.4.18 (EPC and BD at a slot).
fn accept(path: &[Word], due: u64) -> Taken {
    // #1118: at an annulled slot, the interrupt waits for the next word.
    path.iter().find(|w| w.run >= due && !w.annulled).expect("the walk is long enough").taken
}

#[derive(Clone, Copy, Debug)]
enum Source {
    Pi,
    Compare,
}

/// Put the event on every cycle of the program, for each slice budget.
fn sweep(program: Program, source: Source, budgets: &'static [u32]) -> impl Fn(Lane, &mut Report) {
    move |lane, report| {
        // Count steps every second cycle, so Compare needs both alignments.
        let entries: &[u32] = if matches!(source, Source::Compare) { &[0, 1] } else { &[0] };
        for &entry in entries {
            let path = walk(&program, entry);
            let spin = program.at + 4 * (program.words.len() as u32 - 2);
            let spinning = path.iter().find(|w| w.taken.epc == spin).unwrap().run;
            // Only the stepper sees the closing loop's own slot so far.
            let end = spinning + if STEPPED.contains(&lane) { 4 } else { 0 };
            for &budget in budgets {
                for due in 1..=end {
                    let (status, delay) = match source {
                        Source::Pi => (IE | IM_RCP, RCP_TO_CPU_DELAY),
                        Source::Compare if due % 2 != 0 => continue,
                        Source::Compare => (IE | IM_TIMER, 0),
                    };
                    let setup = Setup { entry, budget, status, pi_latency: due, ..Setup::default() };
                    let Some(guest) = Guest::boot(lane, &program, &setup) else { return };
                    match source {
                        Source::Pi => guest.arm_pi(),
                        Source::Compare => guest.arm_compare(due),
                    }
                    let want = accept(&path, due + delay);
                    report.check(format_args!("entry {entry} due {due} budget {budget}"), guest.taken(), Some(want));
                }
            }
        }
    }
}

const WHOLE: &[u32] = &[4096];

fn uncached_spin() -> Program {
    Program {
        words: code::XSPIN_UNCACHED,
        at: 0xa000_2000,
        native: [
            Some(code::xspin_uncached),
            Some(code::xspin_uncached_sparse),
            Some(code::xspin_uncached_fixed),
        ],
    }
}

fn t1_of_parked_guest() -> u32 {
    parked_guest().cpu.gprs[T1] as u32
}

fn parked_guest() -> CanonicalThreadCheckpointEvidenceV1 {
    let mut publications = copy_canonical_thread_publications_v1();
    match (publications.pop(), publications.as_slice()) {
        (Some(CanonicalThreadPublicationV1::Exact(evidence)), []) => evidence,
        other => panic!("expected one published checkpoint, got {other:?}"),
    }
}

// After the macros they use.
mod batches;
mod block;
mod cuts;
mod faults;
mod saves;
mod slots;
mod spans;
mod stepper;
mod waits;
mod wide;
