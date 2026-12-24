//! Step 4: idle batches. The host's idle skip is tested where it lives, in
//! fn64-boot-harness and fn64-shell.
use super::*;

/// Run into the program's own code. The dynamic lane leaves its entry stub in a
/// turn of its own on the issue clock.
fn run_first_turn(lane: Lane) {
    assert!(crate::run_one_step());
    if lane == Lane::Dynamic {
        assert!(crate::run_one_step());
    }
}

/// A batch of `b self / nop` passes, `pass` cycles each, ends before the event.
/// The first step has room for it: a budget above `from` and no other thread.
fn batch_ends_before(program: Program, pass: u64, from: u64) -> impl Fn(Lane, &mut Report) {
    move |lane, report| {
        for due in from..from + pass {
            let setup = Setup {
                pi_latency: due,
                ..Setup::default()
            };
            let Some(guest) = Guest::boot(lane, &program, &setup) else {
                return;
            };
            guest.arm_pi();
            run_first_turn(lane);
            let end = crate::sim_time();
            assert!(end + 2 * pass >= due, "nothing was batched: {end} of {due}");
            report.check(format_args!("due {due}, ended {end}"), end < due, true);
        }
    }
}
lanes!(
    s4_an_idle_batch_ends_before_its_event_dynamic,
    s4_an_idle_batch_ends_before_its_event_native,
    batch_ends_before(program!(XSPIN, xspin, xspin_sparse, xspin_fixed), 2, 3_000)
);
lanes!(
    s4_an_uncached_idle_batch_ends_before_its_event_dynamic,
    s4_an_uncached_idle_batch_ends_before_its_event_native,
    batch_ends_before(uncached_spin(), 80, 3_000)
);

/// No host skips the idle thread on this clock, so its loop is batched as well.
/// The block clock leaves it to the host, one pass per step.
fn an_idle_thread_batches_up_to_compare(lane: Lane, report: &mut Report) {
    const DUE: u64 = 3_000;
    let program = program!(XSPIN, xspin, xspin_sparse, xspin_fixed);
    for (clock, batched) in [(TimingRevision::Issue, true), (TimingRevision::Block, false)] {
        let setup = Setup {
            clock,
            priority: fn64_runtime::OS_PRIORITY_IDLE,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).expect("every lane has a runner");
        guest.arm_compare(DUE);
        run_first_turn(if batched { lane } else { Lane::Dense });
        let end = crate::sim_time();
        report.check(format_args!("{clock:?}, ended {end}"), end >= DUE - 4, batched);
        report.check(format_args!("{clock:?} before Compare, ended {end}"), end < DUE, true);
    }
}
lanes!(
    s4_an_idle_thread_batches_up_to_compare_dynamic,
    s4_an_idle_thread_batches_up_to_compare_native,
    an_idle_thread_batches_up_to_compare
);
