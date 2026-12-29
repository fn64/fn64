//! Step 6: a span may end after any word and nothing changes. The stepper is the
//! oracle: it stops after every word, so wherever a turn of the dynamic lane
//! ends, the stepper stood there on the same cycle with the same state.
use super::*;
use code::random::{i_type, load};
use std::collections::BTreeMap;

const SYSCALL: u32 = 0x0000_000c;
const DATA: u32 = 0x8000_4000;
/// [`PC`] in KSEG1.
const UNCACHED: u32 = PC | 0x2000_0000;

/// Everything a later word could depend on, or a device could have seen.
#[derive(Clone, Debug, PartialEq)]
struct State {
    pc: u32,
    cpu: fn64_cpu_runtime::RecompContextEvidenceSnapshotV1,
    count: (u32, u8, u32, bool),
    last_word: Option<u32>,
    tags: u64,
    memory: u64,
    rcp: (bool, Option<u64>),
}

fn fnv(words: impl IntoIterator<Item = u32>) -> u64 {
    words.into_iter().fold(0xcbf2_9ce4_8422_2325, |hash, word| {
        (hash ^ u64::from(word)).wrapping_mul(0x0100_0000_01b3)
    })
}

impl State {
    /// `None` inside a step.
    fn of(guest: &Guest, program: &Program) -> Option<Self> {
        let (mut cpu, exit) = crate::save_state::parked_cpu()?;
        let BlockExit::Checkpoint(next) = exit else {
            panic!("a turn ended in {exit:?}");
        };
        // The context holds Count as latched before its last word or span.
        cpu.cop0_count = 0;
        let code = (0..program.words.len() as u32).map(|i| program.at + 4 * i);
        let data = (0..0x100).map(|i| DATA - 0x200 + 4 * i);
        Some(Self {
            pc: next.pc.get(),
            cpu,
            count: with_executor(|e| {
                (
                    e.cp0_count(),
                    e.cp0_count_phase(),
                    e.cp0_compare(),
                    e.cp0_timer_pending(),
                )
            }),
            last_word: cpi::predecessor(),
            tags: fnv(cpi::icache_tags().into_iter().chain(cpi::dcache_tags())),
            memory: fnv(code.chain(data).map(|pc| guest.get(pc))),
            rcp: (
                crate::pi::cpu_interrupt_pending(),
                crate::next_device_deadline(),
            ),
        })
    }
}

/// A run that takes interrupts and exceptions all the way: the handler clears
/// PI, sets Compare `period` counts ahead and returns behind the word.
struct Run {
    program: Program,
    status: u64,
    period: u32,
    pi_latency: u64,
    first_compare: u64,
    entry: u32,
    warm: u32,
    end: u64,
}

impl Run {
    fn of(at: u32, program: Program, status: u32, mut rng: code::random::Rng) -> Self {
        Self {
            program: Program { at, ..program },
            status: u64::from(status),
            period: 20 + rng.below(300),
            pi_latency: 1 + u64::from(rng.below(900)),
            first_compare: 2 * u64::from(1 + rng.below(400)),
            entry: 0,
            warm: rng.pick(&[0, 40, u32::MAX]),
            end: 4_000,
        }
    }

    /// Where each turn ended, and how many words ran in the native bank.
    fn turns(&self, lane: Lane, budget: u32) -> (BTreeMap<u64, State>, u64) {
        let setup = Setup {
            entry: self.entry,
            budget,
            status: self.status,
            warm: self.warm,
            pi_latency: self.pi_latency,
            stored: 2,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &self.program, &setup).unwrap();
        let handler = [
            0x3c1b_a460,               // lui k1,0xa460
            0x241a_0002,               // addiu k0,zero,2
            0xaf7a_0010,               // sw k0,0x10(k1)
            0x401a_4800,               // mfc0 k0,Count
            0x275a_0000 | self.period, // addiu k0,k0,period
            0x409a_5800,               // mtc0 k0,Compare
            0x401a_7000,               // mfc0 k0,EPC
            0x275a_0004,               // addiu k0,k0,4
            0x001a_d082,               // srl k0,k0,2
            0x001a_d080,               // sll k0,k0,2
            0x409a_7000,               // mtc0 k0,EPC
            0x4200_0018,               // eret
        ];
        for vector in [TLB_VECTOR, VECTOR] {
            for (i, word) in handler.into_iter().enumerate() {
                guest.put(vector + 4 * i as u32, word);
            }
        }
        for (register, value) in [(0x0c, 0x3ff), (0x18, 524), (0x1c, 11)] {
            assert!(crate::pi::write_raw_mmio_word(VI + register, value));
        }
        guest.arm_pi();
        guest.arm_compare(self.first_compare);
        let mut turns = BTreeMap::new();
        while crate::sim_time() < self.end {
            assert!(crate::run_one_step());
            if let Some(state) = State::of(&guest, &self.program) {
                let twice = turns.insert(crate::sim_time(), state);
                assert!(twice.is_none(), "a turn took no time");
            }
        }
        let live = with_host(|host| host.canonical_recompiled_program.clone()).unwrap();
        let native = (live.install.copy_execution_destinations().into_iter())
            .filter(|run| run.destination.bank == INSTALL_BANK)
            .map(|run| u64::from(run.instructions));
        (turns, native.sum())
    }

    /// Compare every turn, and add up what `lane` did.
    fn check(&self, lane: Lane, budgets: &[u32], case: &str, report: &mut Report, work: &mut Work) {
        let (stepped, _) = self.turns(Lane::Stepped, 1);
        for &budget in budgets {
            let (turns, native) = self.turns(lane, budget);
            work.stepped += stepped.len();
            work.spanned += turns.len();
            work.native += native;
            let last = *stepped.last_key_value().unwrap().0;
            let mut previous = (0, None);
            for (at, state) in turns.into_iter().take_while(|(at, _)| *at <= last) {
                let same = stepped.get(&at) == Some(&state);
                report.check(
                    format_args!("{case} {lane:?} budget {budget} cycle {at}"),
                    same,
                    true,
                );
                if !same {
                    explain(&stepped, previous, at, &state);
                    break;
                }
                previous = (at, Some(state.pc));
            }
        }
    }
}

/// So that no comparison passes because everything was stepped.
#[derive(Debug, Default)]
struct Work {
    /// Turns that the stepper took for the same time.
    stepped: usize,
    spanned: usize,
    native: u64,
}

fn explain(stepped: &BTreeMap<u64, State>, from: (u64, Option<u32>), at: u64, state: &State) {
    eprintln!("the turn from {from:x?} ends at {at:x}, {:#x}", state.pc);
    let Some(want) = stepped.get(&at) else {
        let near = stepped.range(from.0..).take(8).map(|(at, s)| (at, s.pc));
        eprintln!(
            "  the stepper never stood there: {:x?}",
            near.collect::<Vec<_>>()
        );
        return;
    };
    let lines = |state: &State| {
        format!("{state:#x?}")
            .lines()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    for (seen, want) in lines(state)
        .iter()
        .zip(lines(want))
        .filter(|(a, b)| *a != b)
    {
        eprintln!("  {seen} instead of {want}");
    }
}

fn random_run(seed: u64) -> Run {
    let random = code::random::random(seed);
    Run::of(
        random.at,
        stepped_words(&random.words),
        random.status,
        random.rest,
    )
}

#[test]
fn s6_a_span_ends_anywhere_and_changes_nothing() {
    let mut report = Report::default();
    let mut work = Work::default();
    for seed in 0..60 {
        let run = random_run(seed);
        let case = format!("seed {seed}");
        run.check(
            Lane::Dynamic,
            &[1, 2, 3, 7, 4096],
            &case,
            &mut report,
            &mut work,
        );
    }
    report.finish();
    assert!(
        work.spanned < work.stepped,
        "nothing ran in spans: {work:?}"
    );
}

/// Native banks beside the dynamic code around them and in their gaps.
#[test]
fn s7_a_span_in_native_code_ends_anywhere_and_changes_nothing() {
    const VARIANTS: u64 = 3;
    let mut report = Report::default();
    let mut work = Work::default();
    for (seed, banks) in (0..).zip(code::RANDOM) {
        for (shape, &lane) in NATIVE.iter().enumerate() {
            let mut native = [None; 3];
            native[shape] = Some(banks[shape]);
            for variant in 0..VARIANTS {
                let random = code::random::random(seed);
                let program = Program {
                    native,
                    ..stepped_words(&random.words)
                };
                let rng = code::random::Rng(seed * VARIANTS + variant);
                let run = Run::of(random.at, program, random.status, rng);
                let case = format!("seed {seed}.{variant}");
                run.check(lane, &[1, 2, 3, 7, 4096], &case, &mut report, &mut work);
            }
        }
    }
    report.finish();
    assert!(
        work.spanned < work.stepped,
        "nothing ran in spans: {work:?}"
    );
    assert!(
        work.native > work.stepped as u64 / 4,
        "too little native code: {work:?}"
    );
}

/// What the handler recorded, Count and t2 included.
fn recorded(guest: &Guest) -> Option<[u32; 8]> {
    guest
        .run_to_handler()
        .then(|| std::array::from_fn(|i| guest.get(RECORD + 4 * i as u32)))
}

const BUDGETS: [u32; 5] = [1, 2, 3, 5, 4096];

/// Every lane that runs spans and has `program`, with every budget.
fn spanned(program: &Program) -> impl Iterator<Item = (Lane, u32)> {
    let native = std::iter::zip(NATIVE, program.native).filter(|(_, run)| run.is_some());
    let lanes = DYNAMIC.iter().chain(native.map(|(lane, _)| lane));
    lanes.flat_map(|&lane| BUDGETS.map(|budget| (lane, budget)))
}

/// An event at each cycle in `dues`, against the stepper.
fn agrees_with_stepper(
    name: &str,
    program: &Program,
    warm: u32,
    dues: std::ops::Range<u64>,
    report: &mut Report,
) {
    for due in dues {
        let run = |lane, budget| {
            let setup = Setup {
                budget,
                warm,
                pi_latency: due,
                ..Setup::default()
            };
            let guest = Guest::boot(lane, program, &setup).unwrap();
            guest.arm_pi();
            recorded(&guest)
        };
        let want = run(Lane::Stepped, 1);
        assert!(want.is_some(), "{name}: no interrupt at {due}");
        for (lane, budget) in spanned(program) {
            let case = format!("{name}, {lane:?}, due {due}, budget {budget}");
            report.check(case, run(lane, budget), want);
        }
    }
}

/// [`program!`] for its uncached twin.
macro_rules! uncached {
    ($words:ident, $dense:ident, $sparse:ident, $fixed:ident) => {
        Program {
            at: UNCACHED,
            ..program!($words, $dense, $sparse, $fixed)
        }
    };
}

/// The cached program, each with this many of its lines warm, and its uncached twin.
fn every_cut_in_slow_code(name: &str, warm: &[u32], cached: Program, uncached: Program) {
    let mut report = Report::default();
    for &warm in warm {
        let name = format!("{name}, {warm} warm");
        agrees_with_stepper(&name, &cached, warm, 1..220, &mut report);
    }
    let name = format!("{name}, uncached");
    agrees_with_stepper(&name, &uncached, warm[0], 1..700, &mut report);
    report.finish();
}

#[test]
fn s6_every_cut_in_a_slow_ddiv_equals_the_stepper() {
    every_cut_in_slow_code(
        "DDIV",
        &[0, 8],
        program!(XDIVIDE, xdivide, xdivide_sparse, xdivide_fixed),
        uncached!(
            XDIVIDE_UNCACHED,
            xdivide_uncached,
            xdivide_uncached_sparse,
            xdivide_uncached_fixed
        ),
    );
}

#[test]
fn s6_every_cut_after_a_jump_into_a_line_equals_the_stepper() {
    every_cut_in_slow_code(
        "a jump into a line",
        &[0, 8],
        program!(XLAND, xland, xland_sparse, xland_fixed),
        uncached!(
            XLAND_UNCACHED,
            xland_uncached,
            xland_uncached_sparse,
            xland_uncached_fixed
        ),
    );
}

#[test]
fn s6_every_cut_after_a_dropped_line_equals_the_stepper() {
    every_cut_in_slow_code(
        "a line dropped ahead",
        &[16],
        program!(XDROP, xdrop, xdrop_sparse, xdrop_fixed),
        uncached!(
            XDROP_UNCACHED,
            xdrop_uncached,
            xdrop_uncached_sparse,
            xdrop_uncached_fixed
        ),
    );
}

/// The event falls on each cycle of a pass, long after the loop began.
#[test]
fn s6_a_waiting_loop_ends_between_any_two_passes() {
    let mut report = Report::default();
    let idle = program!(XSPIN, xspin, xspin_sparse, xspin_fixed);
    let idle_uncached = uncached!(
        XSPIN_UNCACHED,
        xspin_uncached,
        xspin_uncached_sparse,
        xspin_uncached_fixed
    );
    let counting = program!(XCOUNTING, xcounting, xcounting_sparse, xcounting_fixed);
    let counting_uncached = uncached!(
        XCOUNTING_UNCACHED,
        xcounting_uncached,
        xcounting_uncached_sparse,
        xcounting_uncached_fixed
    );
    for (name, programs) in [
        ("idle", [idle, idle_uncached]),
        ("counting", [counting, counting_uncached]),
    ] {
        for (program, pass) in std::iter::zip(programs, [2, 80]) {
            let at = program.at;
            let name = format!("{name} at {at:#x}");
            agrees_with_stepper(
                &name,
                &program,
                u32::MAX,
                3_000..3_000 + 2 * pass,
                &mut report,
            );
            // Without the batch this proves nothing.
            let setup = Setup {
                pi_latency: 3_000,
                ..Setup::default()
            };
            for lane in [Lane::Dynamic, Lane::Dense, Lane::Sparse, Lane::Fixed] {
                // Only dynamic code batches a loop that counts.
                if lane != Lane::Dynamic && name.starts_with("counting") {
                    continue;
                }
                let guest = Guest::boot(lane, &program, &setup).unwrap();
                guest.arm_pi();
                let turns = std::iter::from_fn(|| {
                    assert!(crate::run_one_step());
                    (crate::sim_time() < 3_000).then_some(())
                });
                assert!(turns.count() < 20, "{name}, {lane:?}: nothing was batched");
            }
        }
    }
    report.finish();
}

/// Status writes that shut and open the interrupts, with an event at each cycle.
#[test]
fn s7b_an_interrupt_gate_equals_the_stepper() {
    let mut report = Report::default();
    let program = program!(XGATE, xgate, xgate_sparse, xgate_fixed);
    for warm in [0, u32::MAX] {
        let name = format!("a gate, {warm} warm");
        agrees_with_stepper(&name, &program, warm, 1..200, &mut report);
    }
    report.finish();
}

/// Count and Random, read in a slot.
#[test]
fn s7b_a_read_in_a_slot_equals_the_stepper() {
    let mut report = Report::default();
    let program = program!(XSLOTREAD, xslotread, xslotread_sparse, xslotread_fixed);
    agrees_with_stepper("a read in a slot", &program, 0, 1..160, &mut report);
    report.finish();
}

#[test]
fn mi_repeat_in_a_generated_span_matches_the_stepper() {
    let program = program!(XREPEAT, xrepeat, xrepeat_sparse, xrepeat_fixed);
    let value = 0x1234_5678;
    let setup = Setup {
        stored: u64::from(value),
        ..Setup::default()
    };
    let run = |lane| {
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        warm_dcache(DATA);
        assert!(crate::pi::write_raw_mmio_word(MI, 0x10f));
        guest.run_to(8);
        let words = [0, 4, 8, 12, 16].map(|offset| guest.get(DATA + 0x100 + offset));
        (
            guest.get(DATA),
            guest.get(DATA + 4),
            words,
            crate::pi::read_raw_mmio_word(MI),
        )
    };
    let stepped = run(Lane::Stepped);
    assert_eq!(
        stepped,
        (value, 0, [value, value, value, value, 0], Some(15))
    );
    for &lane in DYNAMIC.iter().chain(NATIVE) {
        assert_eq!(run(lane), stepped, "{lane:?}");
    }
}

/// SC compares the address that LL was given, not the KSEG0 one of its span.
#[test]
fn s7b_a_link_in_kseg1_equals_the_stepper() {
    let mut report = Report::default();
    let program = program!(XLOCKED, xlocked, xlocked_sparse, xlocked_fixed);
    agrees_with_stepper("a link in KSEG1", &program, u32::MAX, 1..12, &mut report);
    report.finish();
}

/// The gate only takes a turn of its own where it admits a line that it did not
/// admit when the span began.
#[test]
fn s7b_an_interrupt_gate_does_not_end_a_span() {
    /// The word that also admits the timer. The first word runs at 1.
    const ADMITS_MORE: u64 = 13;
    let program = program!(XGATE, xgate, xgate_sparse, xgate_fixed);
    for lane in [Lane::Dynamic, Lane::Dense, Lane::Sparse, Lane::Fixed] {
        let setup = Setup {
            pi_latency: 200,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        guest.arm_pi();
        let mut ends = Vec::new();
        while crate::sim_time() < 30 {
            assert!(crate::run_one_step());
            if crate::sim_time() > 1 && ends.last() != Some(&crate::sim_time()) {
                ends.push(crate::sim_time());
            }
        }
        let wanted = [ADMITS_MORE + 1, ADMITS_MORE + 2];
        assert_eq!(ends[..2], wanted, "{lane:?}");
    }
}

const HOST: u32 = 0x8000_7000;

thread_local! {
    static CALLED: RefCell<Vec<(u64, u32)>> = const { RefCell::new(Vec::new()) };
}

fn host(ctx: &mut RsContext, _mem: &mut Rdram<'_>) {
    CALLED.with_borrow_mut(|calls| calls.push((crate::sim_time(), ctx.r_u32(31))));
    ctx.set_r32(T1 as u8, 0x40);
}

/// A call of a host function ends a span, or the step of a slot that reads a
/// device. It happens once, after the slot has been paid for.
#[test]
fn s6_a_span_and_a_step_call_the_host_alike() {
    let mut report = Report::default();
    for (name, program, bus) in [
        (
            "a span",
            program!(XCALL, xcall, xcall_sparse, xcall_fixed),
            0,
        ),
        (
            "a step", // of lw t0,0x10(a0), PI_STATUS
            program!(XCALL_BUS, xcall_bus, xcall_bus_sparse, xcall_bus_fixed),
            crate::pi::mmio_access_cycles(
                PI + 0x10,
                fn64_runtime::device::access_cost::MmioAccess::Read,
            ),
        ),
    ] {
        for due in 1..12 + u64::from(bus) {
            let run = |lane, budget| {
                CALLED.take();
                let setup = Setup {
                    budget,
                    pi_latency: due,
                    hosts: vec![(HOST, host)],
                    ..Setup::default()
                };
                let guest = Guest::boot(lane, &program, &setup).unwrap();
                guest.arm_pi();
                (recorded(&guest), CALLED.take())
            };
            let want = run(Lane::Stepped, 1);
            // The slot runs at 3. An interrupt up to there comes first, and
            // the handler does not return.
            let call = (due > 3).then_some((4 + u64::from(bus), PC + 12));
            report.check(
                format_args!("{name}, due {due}"),
                &want.1,
                &call.into_iter().collect(),
            );
            for (lane, budget) in spanned(&program) {
                let case = format!("{name}, {lane:?}, due {due}, budget {budget}");
                report.check(case, &run(lane, budget), &want);
            }
        }
    }
    report.finish();
}

/// HostKernel stops its own thread at an exception, once the entry is paid.
fn host_scheduled_fault(lane: Lane, report: &mut Report) {
    for (name, words, at, slot) in [
        ("alone", [ADDIU_T1, SYSCALL], PC + 4, false),
        ("in a slot", [0x1000_0001, SYSCALL], PC, true),
    ] {
        let setup = Setup {
            host_kernel: true,
            ..Setup::default()
        };
        let Some(_guest) = Guest::boot(lane, &stepped_words(&words), &setup) else {
            return;
        };
        with_host(|host| host.thread_handle_vrams.insert(THREAD, 0x8000_0280));
        // With no thread left, the turn that stops this one goes on to the
        // next event.
        let (cpu, stopped) = loop {
            let before = crate::sim_time();
            assert!(before < 100, "the thread did not stop");
            assert!(crate::run_one_step());
            let publications = copy_canonical_thread_publications_v1();
            if let [CanonicalThreadPublicationV1::ParkedFaultOpaque {
                post_exception_cpu, ..
            }] = publications.as_slice()
            {
                break (post_exception_cpu.clone(), before);
            }
        };
        let (epc, cause) = (cpu.cop0_epc, cpu.cop0_cause);
        let seen = (epc, cause >> 31 != 0, cause >> 2 & 31, stopped);
        // SYSCALL runs at 2.
        let end = 3 + u64::from(EXCEPTION_ENTRY_STALL);
        let epc = GuestPc::new(at).sign_extended();
        report.check(name, seen, (epc, slot, 8, end));
    }
}
stepped_alone!(
    s6_a_host_scheduled_thread_stops_at_its_fault,
    host_scheduled_fault
);

/// A slot that cannot be fetched is the stepper's. The branch waits for its own
/// line, and an event in that wait comes before it.
#[test]
fn s6_an_unreadable_slot_leaves_its_branch_to_the_stepper() {
    let mut report = Report::default();
    // BNE, taken; BNEL, annulled; BC1T with COP1 disabled.
    for branch in [0x1400_0002, 0x5400_0002, 0x4501_0002] {
        for due in 1..100 {
            let run = |lane, budget| {
                let setup = Setup {
                    budget,
                    pi_latency: due,
                    ..Setup::default()
                };
                let guest = slots::at_the_end_of_a_page(lane, branch, &setup).unwrap();
                guest.arm_pi();
                recorded(&guest)
            };
            let want = run(Lane::Stepped, 1);
            // Two words at a time, a turn starts at the branch.
            for budget in [2, 4096] {
                let case = format!("{branch:#x}, due {due}, budget {budget}");
                report.check(case, run(Lane::Dynamic, budget), want);
            }
        }
    }
    report.finish();
}

/// Runs `words` at 0x100 of a page that TLB entry 0 maps for address space 0.
/// `lo1` maps the page after it. Entry 1 belongs to address space 7, whose
/// EntryHi stays in t2, and t1 is 1.
fn mapped(lane: Lane, setup: &Setup, lo1: u32, words: &[u32]) -> Option<Guest> {
    const FRAME: u32 = 0x7000;
    let enter = [
        &[li(8, FRAME >> 6 | 0x1e), mtc0(8, ENTRY_LO0)], // valid, dirty, not global
        &load(8, lo1)[..],
        &[
            mtc0(8, ENTRY_LO1),
            mtc0(0, PAGE_MASK),
            li(9, 1),
            mtc0(9, INDEX),
        ],
        &load(10, 0x1_0007),
        &[
            mtc0(10, ENTRY_HI),
            TLBWI,
            mtc0(0, INDEX),
            mtc0(0, ENTRY_HI),
            TLBWI,
            0,
            0,
        ],
        &[li(8, 0x100), 8 << 21 | 8, 0], // jr t0
    ]
    .concat();
    let guest = Guest::boot(lane, &stepped_words(&enter), setup)?;
    for (i, &word) in words.iter().enumerate() {
        guest.put(0x8000_0100 | FRAME + 4 * i as u32, word);
    }
    Some(guest)
}

const TLBWI: u32 = 0x4200_0002;
const INDEX: u32 = 0;
const ENTRY_LO0: u32 = 2;
const ENTRY_LO1: u32 = 3;
const PAGE_MASK: u32 = 5;
const ENTRY_HI: u32 = 10;

fn mtc0(register: u32, to: u32) -> u32 {
    0x4080_0000 | register << 16 | to << 11
}

/// ori register,zero,value
fn li(register: u32, value: u32) -> u32 {
    i_type(13, 0, register, value)
}

/// Mapped code changes its own translation. The next word faults, wherever the
/// block that holds it was cut.
fn code_that_unmaps_itself(lane: Lane, report: &mut Report) {
    const TLBR: u32 = 0x4200_0001;
    for (name, words, faults_at) in [
        ("DMTC0 EntryHi", vec![0x40aa_5000], 0x104),
        ("MTC0 EntryHi", vec![mtc0(10, ENTRY_HI)], 0x104),
        ("TLBWI", vec![mtc0(0, ENTRY_LO0), TLBWI], 0x108),
        ("TLBR", vec![mtc0(9, INDEX), TLBR], 0x108),
    ] {
        let words = [words, vec![ADDIU_T1; 4]].concat();
        for budget in BUDGETS {
            let setup = Setup {
                status: 0,
                budget,
                ..Setup::default()
            };
            let Some(guest) = mapped(lane, &setup, 0, &words) else {
                return;
            };
            let seen = guest.taken().map(|t| (t.epc, t.slot, t.code));
            let case = format_args!("{name}, budget {budget}").to_string();
            report.check(case, seen, Some((faults_at, false, 2)));
        }
    }
}
stepped_alone!(
    s6_code_that_unmaps_itself_faults_at_once,
    code_that_unmaps_itself
);

/// A slot reads MI_INTR through the link its own branch has just written. The
/// old link points to RDRAM.
fn slot_through_its_own_link(lane: Lane, report: &mut Report) {
    const MI_PAGE: u32 = 0x0430_0000 >> 6 | 0x16; // uncached, valid, dirty
    let words = [
        29 << 21 | 31 << 11 | 0x25,          // or ra,sp,zero
        0x0c00_0000 | 0x110 >> 2,            // jal 0x110
        i_type(0x23, 31, 9, 0x1008 - 0x10c), // lw t1,(ra)
        0,
        SYSCALL,
    ];
    let setup = Setup {
        status: 0,
        ..Setup::default()
    };
    let Some(guest) = mapped(lane, &setup, MI_PAGE, &words) else {
        return;
    };
    guest.arm_pi();
    let seen = guest.taken().map(|t| (t.epc, t.t1, t.ra));
    report.check(
        "MI_INTR",
        seen,
        Some((0x110, InterruptSource::Pi.bit(), 0x10c)),
    );
}
stepped_alone!(
    s6_a_slot_reaches_a_device_through_its_own_link,
    slot_through_its_own_link
);

/// A session can start with its native entry withheld. That one word is the
/// dynamic lane's, and the next one is native, in the same span.
#[test]
fn s6_a_withheld_entry_gets_one_dynamic_turn() {
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    // Before an event at 1 there is no room for a span, so the word is stepped.
    for due in [1, 2, 50] {
        let setup = Setup {
            withheld: true,
            pi_latency: due,
            ..Setup::default()
        };
        let guest = Guest::boot(Lane::Dense, &program, &setup).unwrap();
        guest.arm_pi();
        let withheld = guest.withheld.as_ref().unwrap();
        assert!(withheld.get().is_some());
        assert!(crate::run_one_step());
        let telemetry = copy_dynamic_mapped_execution_telemetry_v1().aggregates;
        let dynamic: u64 = telemetry.iter().map(|unit| unit.charged_instructions).sum();
        assert_eq!(
            (dynamic, withheld.get()),
            (u64::from(due > 1), None),
            "due {due}"
        );
        assert_eq!(crate::sim_time() > 2, due > 2, "due {due}");
    }
}

/// Dynamic code stores into a native bank and then enters it. The bank must not
/// run the word it was compiled from, straight or in a slot.
fn a_store_into_a_native_bank(clock: TimingRevision, lanes: &[Lane]) {
    const AWAY: u32 = 0x400;
    const NEW: u32 = 0x2509_0040; // addiu t1,t0,0x40
    const SW: u32 = 0xad6c_0000; // sw t4,0(t3)

    // The fifth word of each is `addu t1,t0,t0` or, in a slot, `addiu t1,t1,1`.
    let programs = [
        (
            "xload",
            program!(XLOAD, xload, xload_sparse, xload_fixed),
            0x45,
            10,
        ),
        (
            "xbranch",
            program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
            0x40,
            1,
        ),
    ];
    let changed = PC + 4 * 4;
    let head = [load(11, changed), load(12, NEW), load(13, PC)].concat();
    let [j, jal] = [2, 3].map(|op| op << 26 | PC >> 2 & 0x03ff_ffff);
    let (jr, jalr) = (13 << 21 | 8, 13 << 21 | 31 << 11 | 9); // through t5
    let cases: [(&str, &[u32]); 7] = [
        ("straight", &[SW, j, 0]),
        ("then plain words", &[SW, ADDIU_T1, ADDIU_T1, j, 0]),
        ("in the slot of J", &[j, SW]),
        ("in the slot of JAL", &[jal, SW]),
        ("in the slot of JR", &[jr, SW]),
        ("in the slot of JALR", &[jalr, SW]),
        ("no store", &[0, j, 0]),
    ];
    let mut report = Report::default();
    for ((name, tail), (into, program, new, old)) in
        (cases.iter()).flat_map(|case| programs.iter().map(move |program| (case, program)))
    {
        let want = if *name == "no store" { *old } else { *new };
        for &lane in lanes {
            for budget in [2, 3, 5, 9, 4096] {
                let setup = Setup {
                    entry: AWAY,
                    budget,
                    clock,
                    ..Setup::default()
                };
                let guest = Guest::boot(lane, program, &setup).unwrap();
                for (i, &word) in head.iter().chain(*tail).enumerate() {
                    guest.put(PC + 4 * (AWAY + i as u32), word);
                }
                let t1 = loop {
                    assert!(crate::run_one_step());
                    if crate::sim_time() < 600 {
                        continue;
                    }
                    if let Some((cpu, _)) = crate::save_state::parked_cpu() {
                        break cpu.gprs[T1];
                    }
                };
                report.check(
                    format_args!("{name}, {into}, {lane:?}, budget {budget}"),
                    t1,
                    want,
                );
            }
        }
    }
    report.finish();
}

#[test]
fn s7_a_store_into_a_native_bank_retires_it() {
    a_store_into_a_native_bank(
        TimingRevision::Issue,
        &[
            Lane::Dynamic,
            Lane::SteppedDense,
            Lane::Dense,
            Lane::Sparse,
            Lane::Fixed,
        ],
    );
}

#[test]
fn control_a_store_into_a_native_bank_retires_it_on_the_block_clock() {
    a_store_into_a_native_bank(
        TimingRevision::Block,
        &[Lane::Dynamic, Lane::Dense, Lane::Sparse, Lane::Fixed],
    );
}

/// Faulting `CACHE` instructions (both straight-line and in a branch delay
/// slot) inside flattened dense, sparse and fixed-turn shards must match the
/// reference stepper on both `Block` and `Issue` clocks.
#[test]
fn flattened_cache_faults_match_stepper_on_block_and_issue_clocks() {
    let programs = [
        (
            "straight",
            program!(
                XCACHE_FAULT,
                xcache_fault,
                xcache_fault_sparse,
                xcache_fault_fixed
            ),
            11u32,
            false,
        ),
        (
            "delay_slot",
            program!(
                XCACHE_SLOT_FAULT,
                xcache_slot_fault,
                xcache_slot_fault_sparse,
                xcache_slot_fault_fixed
            ),
            17u32,
            true,
        ),
    ];

    let capture = |lane: Lane, program: &Program, clock: TimingRevision, entry: u32, budget: u32| {
        let setup = Setup {
            entry,
            budget,
            clock,
            status: 0, // disable external interrupts so only the CACHE fault fires
            ..Setup::default()
        };
        let guest = Guest::boot(lane, program, &setup).unwrap();
        let taken = guest.taken().expect("CACHE fault must enter handler");
        let count = guest.get(RECORD);
        let bad_vaddr = crate::save_state::parked_cpu()
            .expect("handler spins at checkpoint")
            .0
            .cop0_badvaddr;
        let tags = cpi::icache_tags().to_vec();
        (taken, count, bad_vaddr, tags)
    };

    let mut report = Report::default();
    for (name, program, expected_t0, expected_slot) in programs {
        for clock in [TimingRevision::Block, TimingRevision::Issue] {
            for entry in [0u32, 2u32] {
                let want_t0 = if entry == 0 { expected_t0 } else { 0 };
                let want_bad = if entry == 0 {
                    0xffff_ffff_8000_0002
                } else {
                    2
                };
                // On Issue clock, compare every lane directly against the
                // reference stepper (including exact Count and cache tags).
                // On Block clock, compare dense/sparse/fixed directly against
                // dynamic (same Block clock) AND verify exception/registers/tags
                // match the reference stepper.
                let (step_taken, step_count, step_bad, step_tags) =
                    capture(Lane::Stepped, &program, TimingRevision::Issue, entry, 1);
                assert_eq!(step_taken.epc, PC + 8, "{name} entry {entry}");
                assert_eq!(step_taken.slot, expected_slot, "{name} entry {entry}");
                assert_eq!(step_taken.code, 4, "{name} entry {entry}: AddressErrorLoad");
                assert_eq!(step_taken.t0, want_t0, "{name} entry {entry}");
                assert_eq!(step_taken.t1, 0, "{name} entry {entry}: post-fault word ran");
                assert_eq!(step_bad, want_bad, "{name} entry {entry}");

                let reference = if clock == TimingRevision::Issue {
                    (step_taken, step_count, step_bad, step_tags.clone())
                } else {
                    capture(Lane::Dynamic, &program, TimingRevision::Block, entry, 128)
                };
                if clock == TimingRevision::Block {
                    assert_eq!(reference.0, step_taken, "{name} block dynamic vs stepper");
                    assert_eq!(reference.2, step_bad, "{name} block dynamic badvaddr");
                    assert_eq!(reference.3, step_tags, "{name} block dynamic tags");
                }

                let budgets: &[u32] = if clock == TimingRevision::Block && expected_slot {
                    &[2, 3, 4, 128]
                } else {
                    &[1, 2, 3, 4, 128]
                };
                for lane in [Lane::Dynamic, Lane::Dense, Lane::Sparse, Lane::Fixed] {
                    for &budget in budgets {
                        let got = capture(lane, &program, clock, entry, budget);
                        report.check(
                            format_args!("{name} {clock:?} {lane:?} entry={entry} budget={budget}"),
                            got,
                            reference.clone(),
                        );
                    }
                }
            }
        }
    }
    report.finish();
}

#[test]
fn mi_repeat_waits_for_a_dirty_write_after_a_failed_conditional_store() {
    for store in [0xe3a5_2000, 0xf3a5_2000] { // sc, scd a1,8192(sp)
        let program = stepped_words(&[
            0xafa5_0008, 0xafa5_000c, // sw a1,8(sp) / sw a1,12(sp)
            0xc3a8_0000, 0x4200_0018, // ll t0,0(sp) / eret
            store,
            0xbfb9_0000, // cache Hit Write Back D,0(sp)
        ]);
        let setup = Setup {
            warm: 0,
            status: 2,
            epc: u64::from(PC + 16),
            stored: 0x1111_1111,
            ..Setup::default()
        };
        let guest = Guest::boot(Lane::Stepped, &program, &setup).unwrap();
        fn64_cpu_runtime::primary_cache::select_exact(true);
        for i in 0..8 {
            guest.put(DATA + 4 * i, 0x5a5a_5a5a);
            guest.put(DATA + 8192 + 4 * i, 0xaaaa_aaaa);
        }
        assert!(crate::pi::write_raw_mmio_word(MI, 0x11f));
        assert_eq!(guest.step_to_pc(PC + 20)[5], 0);
        assert_eq!(crate::pi::read_raw_mmio_word(MI), Some(0x9f));
        for i in 0..8 {
            assert_eq!(guest.get(DATA + 4 * i), 0x5a5a_5a5a);
            assert_eq!(guest.get(DATA + 8192 + 4 * i), 0xaaaa_aaaa);
        }
        guest.step_to_pc(PC + 24);
        assert_eq!(crate::pi::read_raw_mmio_word(MI), Some(0x1f));
        for i in 0..8 {
            assert_eq!(guest.get(DATA + 4 * i), 0x1111_1111);
        }
        fn64_cpu_runtime::primary_cache::select_exact(false);
    }
}

#[test]
fn mi_repeat_skips_clean_eviction_and_hit_miss_then_writes_a_successful_sc() {
    let program = stepped_words(&[
        0x8fa8_2000, 0xc3a8_0000, // lw t0,8192(sp) / ll t0,0(sp)
        0xe3a5_0008, // sc a1,8(sp)
        0xbfb9_2000, 0xbfb9_0000, // Hit Write Back D with mismatching then matching tag
    ]);
    let setup = Setup { warm: 0, ..Setup::default() };
    let guest = Guest::boot(Lane::Stepped, &program, &setup).unwrap();
    fn64_cpu_runtime::primary_cache::select_exact(true);
    assert!(crate::pi::write_raw_mmio_word(MI, 0x10f));
    assert_eq!(guest.step_to_pc(PC + 16)[5], 1);
    assert_eq!(crate::pi::read_raw_mmio_word(MI), Some(0x8f));
    assert_eq!(guest.get(DATA), LOADED);
    guest.step_to_pc(PC + 20);
    assert_eq!(crate::pi::read_raw_mmio_word(MI), Some(0x0f));
    assert_eq!([0, 4, 8, 12].map(|i| guest.get(DATA + i)), [7, 0, 7, 0]);
    fn64_cpu_runtime::primary_cache::select_exact(false);
}
