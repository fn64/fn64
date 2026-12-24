//! Step 6: a span may end after any word and nothing changes. The stepper is the
//! oracle: it stops after every word, so wherever a turn of the dynamic lane
//! ends, the stepper stood there on the same cycle with the same state.
use super::*;
use std::collections::BTreeMap;

const CU1: u64 = 1 << 29;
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
            tags: fnv(cpi::icache_tags()),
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
    fn turns(&self, lane: Lane, budget: u32) -> BTreeMap<u64, State> {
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
        turns
    }

    /// Compare every turn, and return how many each lane took.
    fn check(&self, budgets: &[u32], case: &str, report: &mut Report) -> (usize, usize) {
        let stepped = self.turns(Lane::Stepped, 1);
        let mut spanned = 0;
        for &budget in budgets {
            let turns = self.turns(Lane::Dynamic, budget);
            spanned += turns.len();
            let last = *stepped.last_key_value().unwrap().0;
            let mut previous = (0, None);
            for (at, state) in turns.into_iter().take_while(|(at, _)| *at <= last) {
                let same = stepped.get(&at) == Some(&state);
                report.check(
                    format_args!("{case} budget {budget} cycle {at}"),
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
        (stepped.len() * budgets.len(), spanned)
    }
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

/// SplitMix64, so that a seed names a program for good.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    fn below(&mut self, n: u32) -> u32 {
        (self.next() % u64::from(n)) as u32
    }
    fn pick(&mut self, from: &[u32]) -> u32 {
        from[self.below(from.len() as u32) as usize]
    }
    /// One of t0 to t6.
    fn t(&mut self) -> u32 {
        8 + self.below(7)
    }
}

fn i_type(op: u32, rs: u32, rt: u32, imm: u32) -> u32 {
    op << 26 | rs << 21 | rt << 16 | imm & 0xffff
}

/// lui, ori
fn load(register: u32, value: u32) -> [u32; 2] {
    [
        i_type(15, 0, register, value >> 16),
        i_type(13, register, register, value),
    ]
}

// Set by the program's first words.
const STATUS_ON: u32 = 18;
const STATUS_OFF: u32 = 19;
const CODE: u32 = 20;
const CODE_WORD: u32 = 21;
const MIDDLE: u32 = 22;
const MISALIGNED: u32 = 23;
const FCSR_TRAPS: u32 = 30;

/// Any word but a control transfer.
fn word(rng: &mut Rng, len: u32) -> u32 {
    let (a, b, c) = (rng.t(), rng.t(), rng.t());
    let f = |rng: &mut Rng| 2 * rng.below(5);
    let (fa, fb, fc) = (f(rng), f(rng), f(rng));
    match rng.below(100) {
        0..=17 => i_type(9, a, b, rng.next() as u32), // addiu
        18..=29 => {
            // addu, subu, xor, sltu, daddu, dsubu, add, dsub
            let funct = rng.pick(&[0x21, 0x21, 0x23, 0x26, 0x2b, 0x2d, 0x2f, 0x20, 0x2e]);
            a << 21 | b << 16 | c << 11 | funct
        }
        // mult, multu, div, dmult, ddiv
        30..=33 => a << 21 | b << 16 | rng.pick(&[0x18, 0x19, 0x1a, 0x1c, 0x1e]),
        34..=35 => c << 11 | rng.pick(&[0x10, 0x12]), // mfhi, mflo
        36..=49 => {
            // lb, lh, lwl, lw, lbu, lhu, lwr, ll, ld, ldl
            let (op, align) = [
                (0x20, 1),
                (0x21, 2),
                (0x22, 1),
                (0x23, 4),
                (0x23, 4),
                (0x24, 1),
                (0x25, 2),
                (0x26, 1),
                (0x30, 4),
                (0x37, 8),
                (0x1a, 1),
            ][rng.below(11) as usize];
            let align = if rng.below(25) == 0 { 1 } else { align };
            i_type(op, 29, a, rng.below(0x200) / align * align)
        }
        50..=60 => {
            // sb, sh, swl, sw, swr, sc, sd, sdr
            let (op, align) = [
                (0x28, 1),
                (0x29, 2),
                (0x2a, 1),
                (0x2b, 4),
                (0x2b, 4),
                (0x2e, 1),
                (0x38, 4),
                (0x3f, 8),
                (0x2d, 1),
            ][rng.below(9) as usize];
            let align = if rng.below(25) == 0 { 1 } else { align };
            i_type(op, 29, a, rng.below(0x200) / align * align)
        }
        61..=62 => i_type(rng.pick(&[0x23, 0x2b, 0x31, 0x39]), 15, a, 0), // TLB miss
        63..=64 => i_type(0x23, 4, a, 0x10),                              // PI_STATUS
        65..=66 => i_type(0x23, 6, a, 0x08),                              // MI_INTR
        67 => i_type(0x23, 7, a, 0x10),                                   // VI_CURRENT
        68 => i_type(0x2b, 4, 5, 0x10),                                   // clears PI
        69..=71 => 0x4000_0000 | a << 16 | rng.pick(&[1, 9, 9, 11, 12, 13]) << 11, // mfc0
        72 => 0x4080_6000 | rng.pick(&[STATUS_ON, STATUS_ON, STATUS_OFF]) << 16,
        73 => 0x4080_0000 | a << 16 | rng.pick(&[9, 14]) << 11, // mtc0 Count, EPC
        74 => rng.pick(&[0x4200_0001, 0x4200_0008]),            // tlbr, tlbp
        // cache on the instruction and the data cache, over the program
        75..=76 => i_type(
            0x2f,
            CODE,
            rng.pick(&[0x00, 0x10, 0x01, 0x15]),
            4 * rng.below(len),
        ),
        77 => i_type(0x2b, CODE, CODE_WORD, 4 * (16 + rng.below(len - 16))), // over itself
        78 => a << 21 | b << 16 | rng.pick(&[0x34, 0x36, 0x32]),             // teq, tne, tlt
        79 => rng.pick(&[SYSCALL, 0x0000_000d, 0x0000_000f]),                // syscall, break, sync
        80..=83 => 0x4480_0000 | a << 16 | fa << 11,                         // mtc1
        84..=85 => 0x4400_0000 | a << 16 | fa << 11,                         // mfc1
        86..=93 => {
            let fmt = rng.pick(&[0x4600_0000, 0x4620_0000]);
            // add, sub, mul, div, mov, cvt.w, c.lt, c.eq
            let funct = rng.pick(&[0, 1, 2, 3, 6, 0x24, 0x3c, 0x32]);
            let ft = if funct < 4 || funct >= 0x30 { fb } else { 0 };
            let fd = if funct < 0x30 { fc } else { 0 };
            fmt | ft << 16 | fa << 11 | fd << 6 | funct
        }
        94 => 0x4680_0020 | fa << 11 | fb << 6, // cvt.s.w
        95..=96 => i_type(rng.pick(&[0x31, 0x39]), 29, fa, 4 * rng.below(0x80)), // lwc1, swc1
        97 => i_type(rng.pick(&[0x35, 0x3d]), 29, fa, 8 * rng.below(0x40)), // ldc1, sdc1
        98 => 0x44c0_f800 | rng.pick(&[0, 0, FCSR_TRAPS]) << 16, // ctc1
        _ => 0,
    }
}

/// A branch or jump that stays between the first words and the closing jumps.
fn transfer(rng: &mut Rng, at: u32, len: u32) -> u32 {
    let ahead = 1 + rng.below((len - at - 2).min(7));
    let (a, b) = (rng.t(), rng.t());
    match rng.below(16) {
        0..=3 => i_type(rng.pick(&[4, 5]), a, b, ahead), // beq, bne
        4..=6 => i_type(rng.pick(&[20, 21]), a, b, ahead), // beql, bnel
        7 => i_type(rng.pick(&[6, 7, 22, 23]), a, 0, ahead), // blez, bgtz and likely
        8..=9 => i_type(1, a, rng.pick(&[0, 1, 2, 16, 17, 18, 19]), ahead), // regimm
        10..=11 => 0x4500_0000 | rng.below(4) << 16 | ahead, // bc1f, bc1t and likely
        12..=13 => 0x0c00_0000 | (PC >> 2 & 0x03ff_ffff) + at + 1 + ahead, // jal
        14 => MIDDLE << 21 | 31 << 11 | 9,               // jalr
        _ => rng.pick(&[MIDDLE, MISALIGNED]) << 21 | 8,  // jr
    }
}

fn random_run(seed: u64) -> Run {
    const LEN: u32 = 80;
    let mut rng = Rng(seed);
    let at = if rng.below(4) == 0 { UNCACHED } else { PC };
    let mut on = IE | u64::from(rng.pick(&[0, IM_RCP as u32])) | IM_TIMER;
    if rng.below(4) != 0 {
        on |= CU1;
    }
    let mut words = [
        load(STATUS_ON, on as u32),
        load(STATUS_OFF, on as u32 & !1),
        load(CODE, at),
        load(CODE_WORD, ADDIU_T1),
        load(MIDDLE, at + 4 * (30 + rng.below(30))),
        load(MISALIGNED, at + 4 * (30 + rng.below(30)) + 2),
        load(FCSR_TRAPS, 0xf80),
    ]
    .concat();
    // The handler returns behind the word, so no interrupt may skip these.
    words.push(mtc0(STATUS_ON, 12));
    while (words.len() as u32) < LEN {
        let at = words.len() as u32;
        if at + 2 < LEN && rng.below(6) == 0 {
            words.push(transfer(&mut rng, at, LEN));
            words.push(word(&mut rng, LEN));
        } else {
            words.push(word(&mut rng, LEN));
        }
    }
    // An interrupt on one of these jumps returns behind it.
    let again = 0x0800_0000 | (PC >> 2 & 0x03ff_ffff) + 14;
    words.extend([again, 0].repeat(64));
    Run {
        program: Program {
            at,
            ..stepped_words(&words)
        },
        status: on & !IE,
        period: 20 + rng.below(300),
        pi_latency: 1 + u64::from(rng.below(900)),
        first_compare: 2 * u64::from(1 + rng.below(400)),
        entry: 0,
        warm: rng.pick(&[0, 40, u32::MAX]),
        end: 4_000,
    }
}

#[test]
fn s6_a_span_ends_anywhere_and_changes_nothing() {
    let mut report = Report::default();
    let (mut stepped, mut spanned) = (0, 0);
    for seed in 0..60 {
        let run = random_run(seed);
        let turns = run.check(&[1, 2, 3, 7, 4096], &format!("seed {seed}"), &mut report);
        stepped += turns.0;
        spanned += turns.1;
    }
    assert!(
        report.wrong.is_empty(),
        "{} wrong: {:#?}",
        report.wrong.len(),
        report.wrong
    );
    assert!(
        spanned < stepped,
        "nothing ran in spans: {spanned} turns of {stepped}"
    );
}

/// What the handler recorded, Count and t2 included.
fn recorded(guest: &Guest) -> Option<[u32; 8]> {
    guest
        .run_to_handler()
        .then(|| std::array::from_fn(|i| guest.get(RECORD + 4 * i as u32)))
}

const BUDGETS: [u32; 5] = [1, 2, 3, 5, 4096];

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
        for budget in BUDGETS {
            let case = format_args!("{name}, due {due}, budget {budget}").to_string();
            report.check(case, run(Lane::Dynamic, budget), want);
        }
    }
}

fn every_cut_in_slow_code(at: u32, dues: std::ops::Range<u64>) {
    const LW_T0: u32 = 0x8fa8_0000; // lw t0,0(sp)
    const DDIV: u32 = 0x0108_001e; // ddiv t0,t0
    const MFLO_T1: u32 = 0x0000_4812;
    let mut report = Report::default();
    let divide = [LW_T0, DDIV, MFLO_T1, ADDIU_T1, 0, 0, 0, 0, ADDIU_T1];
    // b +12 into the middle of the next line, and on into the one after it.
    let mut jump = [ADDIU_T1; 20];
    (jump[0], jump[1], jump[15]) = (0x1000_000c, 0, DDIV);
    // cache Hit_Invalidate_I on the next line, 0x2000 - 0x20 below sp.
    let mut drop_line = [ADDIU_T1; 12];
    drop_line[2] = i_type(0x2f, 29, 0x10, 0u32.wrapping_sub(DATA - PC - 0x20));
    for (name, words, warm) in [
        ("DDIV", divide.to_vec(), [0, 8]),
        ("a jump into a line", jump.to_vec(), [0, 8]),
        ("a line dropped ahead", drop_line.to_vec(), [16, 16]),
    ] {
        let program = Program {
            at,
            ..stepped_words(&words)
        };
        let cases = if at == PC { &warm[..] } else { &warm[..1] };
        for &warm in cases {
            let name = format!("{name}, {warm} warm");
            agrees_with_stepper(&name, &program, warm, dues.clone(), &mut report);
        }
    }
    assert!(
        report.wrong.is_empty(),
        "{} wrong: {:#?}",
        report.wrong.len(),
        report.wrong
    );
}

#[test]
fn s6_every_cut_in_a_cold_line_equals_the_stepper() {
    every_cut_in_slow_code(PC, 1..220);
}

#[test]
fn s6_every_cut_in_uncached_code_equals_the_stepper() {
    every_cut_in_slow_code(UNCACHED, 1..700);
}

/// The event falls on each cycle of a pass, long after the loop began.
#[test]
fn s6_a_waiting_loop_ends_between_any_two_passes() {
    const B_SELF: u32 = 0x1000_ffff;
    let mut report = Report::default();
    for (name, slot) in [("idle", 0), ("counting", ADDIU_T1)] {
        for (at, pass) in [(PC, 2), (UNCACHED, 80)] {
            let program = Program {
                at,
                ..stepped_words(&[B_SELF, slot])
            };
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
            let guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
            guest.arm_pi();
            let turns = std::iter::from_fn(|| {
                assert!(crate::run_one_step());
                (crate::sim_time() < 3_000).then_some(())
            });
            assert!(turns.count() < 20, "{name}: nothing was batched");
        }
    }
    assert!(
        report.wrong.is_empty(),
        "{} wrong: {:#?}",
        report.wrong.len(),
        report.wrong
    );
}

const HOST: u32 = 0x8000_7000;
const JAL_HOST: u32 = 0x0c00_0000 | HOST >> 2 & 0x03ff_ffff;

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
    for (name, slot, bus) in [
        ("a span", 0, 0),
        (
            "a step",
            0x8c88_0010, // lw t0,0x10(a0), PI_STATUS
            crate::pi::mmio_access_cycles(
                PI + 0x10,
                fn64_runtime::device::access_cost::MmioAccess::Read,
            ),
        ),
    ] {
        let program = stepped_words(&[0, JAL_HOST, slot, ADDIU_T1]);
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
            for budget in BUDGETS {
                let case = format!("{name}, due {due}, budget {budget}");
                report.check(case, &run(Lane::Dynamic, budget), &want);
            }
        }
    }
    assert!(
        report.wrong.is_empty(),
        "{} wrong: {:#?}",
        report.wrong.len(),
        report.wrong
    );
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
    assert!(
        report.wrong.is_empty(),
        "{} wrong: {:#?}",
        report.wrong.len(),
        report.wrong
    );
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
/// dynamic lane's, in a turn of its own, and the next one is native.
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
        assert_eq!((crate::sim_time(), withheld.get()), (1, None), "due {due}");
    }
}
