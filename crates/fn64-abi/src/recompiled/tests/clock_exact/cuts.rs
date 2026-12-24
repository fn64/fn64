//! Steps 6 and 7: every cut, in each lane.
use super::*;

lanes!(
    #[ignore = "#1087 steps 6 and 7: a cut changes where an interrupt lands"]
    s6_every_slice_budget_gives_the_same_interrupt_dynamic,
    s7_every_slice_budget_gives_the_same_interrupt_native,
    sweep(
        program!(XMIXED, xmixed, xmixed_sparse, xmixed_fixed),
        Source::Pi,
        &[2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 4096]
    )
);

/// EPC and BD for an event at each cycle around `from`, in `b self / nop`
/// whose words cost `word` cycles each.
fn spin(program: Program, word: u64, from: u64) -> impl Fn(Lane, &mut Report) {
    move |lane, report| {
        for due in from..from + 2 * word {
            let setup = Setup {
                pi_latency: due,
                ..Setup::default()
            };
            let Some(guest) = Guest::boot(lane, &program, &setup) else {
                return;
            };
            guest.arm_pi();
            // Word n runs at (n + 1) * word: the stub's cycle, then a stall of
            // word - 1 before each.
            let n = (due + RCP_TO_CPU_DELAY).div_ceil(word) - 1;
            let taken = guest.taken().map(|t| (t.epc, t.slot));
            report.check(
                format_args!("due {due}"),
                taken,
                Some((program.at, n % 2 == 1)),
            );
        }
    }
}
lanes!(
    #[ignore = "#1087 steps 6 and 7: a batch's last pass is not stepped"]
    s6_an_event_lands_exactly_in_an_idle_batch_dynamic,
    s7_an_event_lands_exactly_in_an_idle_batch_native,
    spin(program!(XSPIN, xspin, xspin_sparse, xspin_fixed), 1, 3_000)
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: a batch's last pass is not stepped"]
    s6_an_event_lands_exactly_in_an_uncached_idle_batch_dynamic,
    s7_an_event_lands_exactly_in_an_uncached_idle_batch_native,
    spin(
        uncached_spin(),
        1 + cpi::UNCACHED_FETCH_EXTRA_CYCLES as u64,
        3_000,
    )
);
