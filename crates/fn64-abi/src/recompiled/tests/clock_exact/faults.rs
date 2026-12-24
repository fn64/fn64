//! Step 5c: faults and exception entry, on the stepper alone. The lanes step
//! from steps 6 and 7 on.
use super::stepper::save_between_steps;
use super::*;

/// A data TLB miss at word 3, cycle 4. UM 4.7.6: it beats an interrupt in the
/// same DC cycle. An interrupt one cycle earlier belongs to the word before.
fn fault_against_interrupt(lane: Lane, report: &mut Report) {
    const TLB_LOAD: u32 = 2;
    let program = program!(XMISS, xmiss, xmiss_sparse, xmiss_fixed);
    for due in 2..=6 {
        let setup = Setup {
            pi_latency: due,
            ..Setup::default()
        };
        let Some(guest) = Guest::boot(lane, &program, &setup) else {
            return;
        };
        guest.arm_pi();
        let at = due + RCP_TO_CPU_DELAY;
        let want = if at < 4 {
            (PC + 4 * (at as u32 - 1), 0)
        } else {
            (PC + 12, TLB_LOAD)
        };
        let taken = guest.taken().map(|t| (t.epc, t.code));
        report.check(format_args!("due {due}"), taken, Some(want));
    }
}
stepped!(
    s5c_a_data_tlb_miss_beats_only_a_simultaneous_interrupt,
    fault_against_interrupt
);
lanes!(
    s6_a_data_tlb_miss_beats_only_a_simultaneous_interrupt_dynamic,
    s7_a_data_tlb_miss_beats_only_a_simultaneous_interrupt_native,
    fault_against_interrupt
);

/// User mode cannot fetch from KSEG0, compiled or not.
fn user_mode_in_kernel_code(lane: Lane, report: &mut Report) {
    const USER: u64 = 2 << 3;
    const ADDRESS_LOAD: u32 = 4;
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    for budget in [1, 2, 4096] {
        let setup = Setup {
            status: USER,
            budget,
            ..Setup::default()
        };
        let Some(guest) = Guest::boot(lane, &program, &setup) else {
            return;
        };
        let taken = guest.taken().map(|t| (t.epc, t.code));
        report.check(
            format_args!("budget {budget}"),
            taken,
            Some((PC, ADDRESS_LOAD)),
        );
    }
}
stepped!(
    s7_user_mode_faults_at_a_compiled_kernel_word,
    user_mode_in_kernel_code
);

/// Count is read one word before SYSCALL and by the handler's first word.
/// Over both Count phases the differences add up to the cycles between.
fn exception_entry_cost(lane: Lane, report: &mut Report) {
    let program = Program {
        words: code::XENTRY,
        at: PC,
        native: [Some(code::xentry), Some(code::xentry_sparse), None],
    };
    let mut sum = 0;
    for entry in [0, 1] {
        let setup = Setup {
            entry,
            ..Setup::default()
        };
        let Some(guest) = Guest::boot(lane, &program, &setup) else {
            return;
        };
        assert!(guest.run_to_handler());
        sum += guest.get(RECORD) - guest.get(RECORD + 0x10);
    }
    report.check(
        "cycles from the read to the handler",
        sum,
        2 + EXCEPTION_ENTRY_STALL,
    );
}
stepped!(s5c_exception_entry_costs_two_cycles, exception_entry_cost);
#[test]
fn s6_exception_entry_costs_two_cycles_dynamic() {
    verify(DYNAMIC, exception_entry_cost);
}
#[test]
fn s7_exception_entry_costs_two_cycles_native() {
    verify(&[Lane::Dense, Lane::Sparse], exception_entry_cost);
}

/// The interrupted word pays its base cycle, then the entry.
fn interrupt_entry_cost(lane: Lane, report: &mut Report) {
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    for due in 2..=9 {
        let setup = Setup {
            pi_latency: due,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        guest.arm_pi();
        assert!(guest.run_to_handler());
        let first = due + 1 + u64::from(EXCEPTION_ENTRY_STALL);
        report.check(
            format_args!("due {due}"),
            u64::from(guest.get(RECORD)),
            first / 2,
        );
    }
}
stepped!(
    s5c_interrupt_entry_costs_two_cycles_after_the_word,
    interrupt_entry_cost
);

/// UM Table 6-5: every exception of a word comes before an interrupt due in
/// the same cycle. One due a cycle earlier belongs to the word before.
fn every_fault_against_interrupt(lane: Lane, report: &mut Report) {
    const CU1: u64 = 1 << 29;
    const LUI_T0: u32 = 0x3c08_0000;
    // The faulting word comes last and every word before it takes one cycle.
    let cases: &[(&str, u32, u64, &[u32])] = &[
        ("LW, misaligned", 4, 0, &[0, 0, 0x8fa9_0001]),
        ("SW, misaligned", 5, 0, &[0, 0, 0xafa9_0001]),
        ("LWL, unmapped", 2, 0, &[0, 0, 0x89e9_0000]),
        ("SC, unmapped", 3, 0, &[0, 0, 0xe1e9_0000]),
        ("SYSCALL", 8, 0, &[0, 0, 0x0000_000c]),
        ("BREAK", 9, 0, &[0, 0, 0x0000_000d]),
        ("a reserved word", 10, 0, &[0, 0, 0x0000_0001]),
        ("DIV.D with COP1 disabled", 11, 0, &[0, 0, 0x4622_0003]),
        ("BC1T with COP1 disabled", 11, 0, &[0, 0, 0x4501_0001]),
        ("ADD, overflow", 12, 0, &[0, LUI_T0 | 0x7fff, 0x0108_4820]),
        ("TEQ", 13, 0, &[0, 0, 0x0000_0034]),
        (
            "CTC1, invalid operation enabled",
            15,
            CU1,
            &[LUI_T0 | 1, 0x3508_0800, 0x44c8_f800],
        ),
    ];
    for &(name, code, status, words) in cases {
        for (kind, words, slot) in [
            ("alone", words.to_vec(), false),
            // b +2 before the last word puts that one in a slot.
            (
                "in a slot",
                [&words[..2], &[0x1000_0002, words[2]]].concat(),
                true,
            ),
        ] {
            if slot && name.starts_with("BC1T") {
                continue;
            }
            // The word's index, and the cycle it runs at.
            let index = words.len() as u32 - 1;
            let runs = u64::from(index) + 1;
            let before = (PC + 4 * (index - 1), false, 0);
            let own = (PC + 4 * (index - u32::from(slot)), slot, code);
            for (due, want) in [(runs - 1, before), (runs, own), (runs + 1, own)] {
                let setup = Setup {
                    status: IE | IM_RCP | status,
                    pi_latency: due,
                    ..Setup::default()
                };
                let Some(guest) = Guest::boot(lane, &stepped_words(&words), &setup) else {
                    return;
                };
                guest.arm_pi();
                let seen = guest.taken().map(|t| (t.epc, t.slot, t.code));
                report.check(format_args!("{name} {kind}, due {due}"), seen, Some(want));
            }
        }
    }
}
stepped_alone!(
    s5c_every_exception_beats_an_interrupt_of_its_own_cycle,
    every_fault_against_interrupt
);

/// UM 4.7.7: coprocessor unusable comes before the multicycle stall, so DIV.D
/// with COP1 disabled never serves its 57 cycles. The refill it does pay.
fn no_stall_before_an_early_fault(lane: Lane, report: &mut Report) {
    const DIV_D: u32 = 0x4622_0003;
    for (words, warm, refill) in [
        (&[0, 0, DIV_D][..], u32::MAX, 0),
        (&[0, 0, 0, 0, 0, 0, 0, 0, DIV_D], 8, REFILL),
    ] {
        let mut sum = 0;
        for entry in [0, 1] {
            let setup = Setup {
                entry,
                status: 0,
                warm,
                ..Setup::default()
            };
            let Some(guest) = Guest::boot(lane, &stepped_words(words), &setup) else {
                return;
            };
            assert!(guest.run_to_handler());
            sum += u64::from(guest.get(RECORD));
        }
        // DIV.D runs at its index plus 1, or one cycle earlier.
        let runs = words.len() as u64 + refill;
        report.check(
            format_args!("refill {refill}"),
            sum,
            runs + u64::from(EXCEPTION_ENTRY_STALL),
        );
    }
}
stepped_alone!(
    s5c_an_early_fault_pays_no_multicycle_stall,
    no_stall_before_an_early_fault
);

stepped!(
    s5c_a_save_after_an_exception_changes_nothing,
    save_between_steps(
        program!(XMISS, xmiss, xmiss_sparse, xmiss_fixed),
        u32::MAX,
        60,
        0
    )
);
