//! Step 5c: faults and exception entry.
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
lanes!(
    #[ignore = "#1087 step 5c: an earlier interrupt loses to a later fault"]
    s5c_a_data_tlb_miss_beats_only_a_simultaneous_interrupt_dynamic,
    s5c_a_data_tlb_miss_beats_only_a_simultaneous_interrupt_native,
    fault_against_interrupt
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
#[test]
#[ignore = "#1087 step 5c: exception entry is free"]
fn s5c_exception_entry_costs_two_cycles_dynamic() {
    verify(DYNAMIC, exception_entry_cost);
}
#[test]
#[ignore = "#1087 step 5c: exception entry is free"]
fn s5c_exception_entry_costs_two_cycles_native() {
    verify(&[Lane::Dense, Lane::Sparse], exception_entry_cost);
}
