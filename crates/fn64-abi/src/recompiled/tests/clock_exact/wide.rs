//! #1149. Code at an address that no 32-bit PC names. No bank holds it, so the
//! stepper runs it on the issue clock and single units on the block clock.
use super::*;
use crate::save_state::{capture, LoadableState};
use fn64_cpu_runtime::RecompContextEvidenceSnapshotV1 as Cpu;

/// Status.KX.
const KX: u64 = 1 << 7;
/// Cached, through XKPHYS, at physical 0x3000.
const WIDE: u64 = 0x9800_0000_0000_3000;
const THERE: u32 = 0x8000_3000;
const T2: usize = 10;
const RA: usize = 31;
/// What `ra` holds in a program that has not linked.
const NONE: u64 = GuestPc::new(THREAD_RETURN_SENTINEL).sign_extended();

const B: u32 = 0x1000_0000;
const JR_T0: u32 = 0x0100_0008;
const JALR_T0: u32 = 0x0100_f809;
const JR_RA: u32 = 0x03e0_0008;
const SYSCALL: u32 = 0x0000_000c;
const BREAK: u32 = 0x0000_000d;
const ADDIU_T2: u32 = 0x254a_0001;
/// lw t1,(t7), unmapped
const MISS: u32 = 0x8de9_0000;

/// t0 = `address`, in six words.
fn load_t0(address: u64) -> [u32; 6] {
    let [a, b, c, d] = [48, 32, 16, 0].map(|shift| (address >> shift) as u32 & 0xffff);
    let shift = 8 << 16 | 8 << 11 | 16 << 6 | 0x38; // dsll t0,t0,16
    let ori = 0x3508_0000;
    [0x3c08_0000 | a, ori | b, shift, ori | c, shift, ori | d]
}

/// `words` at [`WIDE`], entered from 32-bit code by the last of `enter`.
fn boot(lane: Lane, setup: &Setup, enter: &[u32], words: &[u32]) -> Option<Guest> {
    let guest = Guest::boot(lane, &stepped_words(enter), setup)?;
    for (i, &word) in words.iter().enumerate() {
        guest.put(THERE + 4 * i as u32, word);
    }
    Some(guest)
}

fn both_clocks(status: u64) -> [Setup; 2] {
    [TimingRevision::Issue, TimingRevision::Block].map(|clock| Setup {
        status,
        clock,
        ..Setup::default()
    })
}

fn cpu_in_handler(guest: &Guest) -> Cpu {
    assert!(guest.run_to_handler());
    parked_guest().cpu
}

/// EPC, Cause.BD, ExcCode, t1 and ra.
fn end(cpu: &Cpu) -> (u64, bool, u32, u64, u64) {
    let cause = cpu.cop0_cause;
    (
        cpu.cop0_epc,
        cause >> 31 != 0,
        cause >> 2 & 31,
        cpu.gprs[T1],
        cpu.gprs[RA],
    )
}

fn ends(lane: Lane, report: &mut Report) {
    const TLB_LOAD: u32 = 2;
    const ADDRESS_LOAD: u32 = 4;
    const SYSTEM_CALL: u32 = 8;
    const BREAKPOINT: u32 = 9;
    let jump = |link: u32, word: u32| (2 + link) << 26 | (0x3000 >> 2) + word;
    let back = GuestPc::new(PC + 32).sign_extended();
    let cases: &[(&str, u32, &[u32], (u64, bool, u32, u64, u64))] = &[
        (
            "SYSCALL",
            JR_T0,
            &[ADDIU_T1, SYSCALL],
            (WIDE + 4, false, SYSTEM_CALL, 1, NONE),
        ),
        (
            "SYSCALL in a slot",
            JR_T0,
            &[ADDIU_T1, B | 1, SYSCALL],
            (WIDE + 4, true, SYSTEM_CALL, 1, NONE),
        ),
        (
            "a miss in a slot",
            JR_T0,
            &[jump(1, 4), MISS],
            (WIDE, true, TLB_LOAD, 0, WIDE + 8),
        ),
        (
            "B, J and JAL",
            JR_T0,
            &[B | 2, ADDIU_T1, SYSCALL, jump(0, 6), ADDIU_T1, SYSCALL, jump(1, 9), ADDIU_T1, 0, SYSCALL],
            (WIDE + 36, false, SYSTEM_CALL, 3, WIDE + 32),
        ),
        (
            "BNEL that is not taken",
            JR_T0,
            &[0x5400_0001, ADDIU_T1, SYSCALL],
            (WIDE + 8, false, SYSTEM_CALL, 0, NONE),
        ),
        (
            "J in J",
            JR_T0,
            &[jump(0, 4), jump(0, 6), 0, 0, ADDIU_T1, SYSCALL, SYSCALL],
            (WIDE + 24, false, SYSTEM_CALL, 1, NONE),
        ),
        // `ra` is behind the jump into wide code, where the program idles.
        (
            "a function that returns",
            JALR_T0,
            &[ADDIU_T1, JR_RA, ADDIU_T1],
            (back, false, BREAKPOINT, 2, back),
        ),
        (
            "a jump to a misaligned address",
            JR_T0,
            &[0x3508_0002, JR_T0, ADDIU_T1], // ori t0,t0,2
            (WIDE + 2, false, ADDRESS_LOAD, 1, NONE),
        ),
    ];
    for &(name, jump, words, want) in cases {
        for setup in both_clocks(KX) {
            let enter = [&load_t0(WIDE)[..], &[jump, 0, BREAK]].concat();
            let Some(guest) = boot(lane, &setup, &enter, words) else {
                return;
            };
            let cpu = cpu_in_handler(&guest);
            report.check(format_args!("{name} {:?}", setup.clock), end(&cpu), want);
            report.check(format_args!("{name}: no wide PC is left"), cpu.wide_pc, None);
            if want.2 == ADDRESS_LOAD {
                report.check(format_args!("{name}: BadVAddr"), cpu.cop0_badvaddr, want.0);
            }
        }
    }
}
stepped_alone!(wide_code_ends_like_any_other, ends);

/// ERET enters wide code, and leaves it.
fn eret_both_ways(lane: Lane, report: &mut Report) {
    const ERET: u32 = 0x4200_0018;
    const DMTC0_T0_EPC: u32 = 0x40a8_7000;
    let back = PC + 40;
    // t0 = `back`, sign-extended
    let out = [0x3c08_0000 | back >> 16, 0x3508_0000 | back & 0xffff, DMTC0_T0_EPC, ERET];
    for setup in both_clocks(KX) {
        let enter = [&load_t0(WIDE)[..], &[DMTC0_T0_EPC, ERET, SYSCALL, SYSCALL, ADDIU_T1, BREAK]].concat();
        let words = [&[ADDIU_T1][..], &out].concat();
        let Some(guest) = boot(lane, &setup, &enter, &words) else {
            return;
        };
        let want = (GuestPc::new(back + 4).sign_extended(), false, 9, 2, NONE);
        report.check(format_args!("{:?}", setup.clock), end(&cpu_in_handler(&guest)), want);
    }
}
stepped_alone!(eret_enters_and_leaves_wide_code, eret_both_ways);

/// A loop of three words that counts in t1, and in t2 in its slot.
const LOOP: [u32; 3] = [ADDIU_T1, B | 0xfffe, ADDIU_T2];

/// An interrupt returns to the word it came before, or to the branch in front.
fn interrupts(lane: Lane, report: &mut Report) {
    let mut seen = std::collections::BTreeSet::new();
    // The loop is past its cold line.
    for due in 80..95 {
        for setup in both_clocks(KX | IE | IM_RCP) {
            let setup = Setup {
                pi_latency: due,
                ..setup
            };
            let enter = [&load_t0(WIDE)[..], &[JR_T0, 0]].concat();
            let Some(guest) = boot(lane, &setup, &enter, &LOOP) else {
                return;
            };
            guest.arm_pi();
            let cpu = cpu_in_handler(&guest);
            let (epc, slot, code, t1, _) = end(&cpu);
            let case = format!("due {due} {:?}: {epc:#x} {slot} {t1}", setup.clock);
            // In front of word 0 both are equal, elsewhere t1 is ahead.
            let ahead = u64::from(epc != WIDE);
            report.check(&case, (code, t1 - cpu.gprs[T2]), (0, ahead));
            report.check(&case, matches!((epc - WIDE, slot), (0 | 4, false) | (4, true)), true);
            if setup.clock == TimingRevision::Issue {
                seen.insert((epc, slot));
            }
        }
    }
    let places = [(WIDE, false), (WIDE + 4, false), (WIDE + 4, true)];
    report.check("places on the issue clock", seen, places.into());
}
stepped_alone!(an_interrupt_returns_to_its_place_in_wide_code, interrupts);

/// A save in wide code goes on there.
fn saves(lane: Lane, report: &mut Report) {
    for setup in both_clocks(KX | IE | IM_RCP) {
        let setup = Setup {
            pi_latency: 200,
            ..setup
        };
        let enter = [&load_t0(WIDE)[..], &[JR_T0, 0]].concat();
        let Some(guest) = boot(lane, &setup, &enter, &LOOP) else {
            return;
        };
        guest.arm_pi();
        let saved = loop {
            assert!(crate::run_one_step());
            let wide = crate::save_state::parked_cpu().and_then(|(cpu, _)| cpu.wide_pc);
            if wide.is_some_and(|pc| pc == WIDE + 4) || crate::sim_time() > 180 {
                break capture().unwrap();
            }
        };
        report.check("saved in wide code", parked_guest().cpu.wide_pc.is_some(), true);
        let want = cpu_in_handler(&guest);
        LoadableState::decode(&saved).unwrap().restore().unwrap();
        let (cpu, _) = crate::save_state::parked_cpu().unwrap();
        report.check("restored in wide code", cpu.wide_pc.is_some(), true);
        report.check(format_args!("{:?}", setup.clock), end(&cpu_in_handler(&guest)), end(&want));
    }
}
stepped_alone!(a_save_in_wide_code_goes_on_there, saves);

/// The word that a store changes is the word that runs next.
fn stores_into_itself(lane: Lane, report: &mut Report) {
    // lui t2,ADDIU_T1's upper half / ori / sw t2,16(t0)
    let words = [
        0x3c0a_0000 | ADDIU_T1 >> 16,
        0x354a_0000 | ADDIU_T1 & 0xffff,
        0xad0a_0010,
        0,
        SYSCALL,
        SYSCALL,
    ];
    for setup in both_clocks(KX) {
        let enter = [&load_t0(WIDE)[..], &[JR_T0, 0]].concat();
        let Some(guest) = boot(lane, &setup, &enter, &words) else {
            return;
        };
        let want = (WIDE + 20, false, 8, 1, NONE);
        report.check(format_args!("{:?}", setup.clock), end(&cpu_in_handler(&guest)), want);
    }
}
stepped_alone!(wide_code_runs_the_word_it_stored, stores_into_itself);

/// The guest's copy of a function that the host replaces does not run.
#[test]
fn wide_code_stops_at_a_host_function() {
    fn host(_: &mut RsContext, _: &mut Rdram<'_>) {
        unreachable!("it is not called by a wide address");
    }
    for lane in [Lane::Stepped, Lane::Dynamic] {
        for setup in both_clocks(KX) {
            let clock = setup.clock;
            let setup = Setup {
                hosts: vec![(THERE + 4, host)],
                ..setup
            };
            let enter = [&load_t0(WIDE)[..], &[JR_T0, 0]].concat();
            let Some(guest) = boot(lane, &setup, &enter, &[ADDIU_T1, SYSCALL]) else {
                continue;
            };
            let run = std::panic::AssertUnwindSafe(|| guest.run_to_handler());
            let panic = std::panic::catch_unwind(run).expect_err("the guest's copy ran");
            let text = panic.downcast_ref::<String>().unwrap();
            assert!(text.contains("reached the host function"), "{lane:?} {clock:?}: {text}");
        }
    }
}
