//! Step 4: idle batches. The host's idle skip is tested where it lives, in
//! fn64-boot-harness and fn64-shell.
use super::*;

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
            assert!(crate::run_one_step());
            let end = crate::sim_time();
            assert!(end + 2 * pass >= due, "nothing was batched: {end} of {due}");
            report.check(format_args!("due {due}, ended {end}"), end < due, true);
        }
    }
}
lanes!(
    #[ignore = "#1087 step 4: a batch rounds up past its event"]
    s4_an_idle_batch_ends_before_its_event_dynamic,
    s4_an_idle_batch_ends_before_its_event_native,
    batch_ends_before(program!(XSPIN, xspin, xspin_sparse, xspin_fixed), 2, 3_000)
);
lanes!(
    #[ignore = "#1087 step 4: a batch rounds up past its event"]
    s4_an_uncached_idle_batch_ends_before_its_event_dynamic,
    s4_an_uncached_idle_batch_ends_before_its_event_native,
    batch_ends_before(uncached_spin(), 80, 3_000)
);
