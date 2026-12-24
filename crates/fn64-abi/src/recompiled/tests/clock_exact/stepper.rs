//! Step 5a: plain words, stalls and device accesses.
use super::*;

lanes!(
    #[ignore = "#1087 step 5a: an interrupt waits for the end of the slice"]
    s5a_an_interrupt_lands_on_its_own_word_dynamic,
    s5a_an_interrupt_lands_on_its_own_word_native,
    sweep(
        program!(XLINE, xline, xline_sparse, xline_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 step 5a: an interrupt waits for the end of the slice"]
    s5a_an_interrupt_in_a_load_use_stall_lands_on_the_consumer_dynamic,
    s5a_an_interrupt_in_a_load_use_stall_lands_on_the_consumer_native,
    sweep(
        program!(XLOAD, xload, xload_sparse, xload_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 step 5a: an interrupt waits for the end of the slice"]
    s5a_an_interrupt_in_a_multiply_lands_on_the_multiply_dynamic,
    s5a_an_interrupt_in_a_multiply_lands_on_the_multiply_native,
    sweep(
        program!(XMULT, xmult, xmult_sparse, xmult_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 step 5a: Compare cuts by words, not cycles"]
    s5a_compare_in_a_multiply_lands_on_the_multiply_dynamic,
    s5a_compare_in_a_multiply_lands_on_the_multiply_native,
    sweep(
        program!(XMULT, xmult, xmult_sparse, xmult_fixed),
        Source::Compare,
        WHOLE
    )
);
lanes!(
    control_compare_lands_on_its_own_plain_word_dynamic,
    control_compare_lands_on_its_own_plain_word_native,
    sweep(
        program!(XLINE, xline, xline_sparse, xline_fixed),
        Source::Compare,
        WHOLE
    )
);

/// A DMA started by a word that runs at `s` is due at `s` plus its latency,
/// inside the same slice.
fn dma_started_inside_a_slice(lane: Lane, report: &mut Report) {
    let program = program!(XDMA, xdma, xdma_sparse, xdma_fixed);
    for before in 0..=8 {
        for latency in [1, 2, 20, 31] {
            let setup = Setup {
                entry: 8 - before,
                pi_latency: latency,
                ..Setup::default()
            };
            let Some(guest) = Guest::boot(lane, &program, &setup) else {
                return;
            };
            guest.aim_pi();
            let started = 1 + u64::from(before);
            // Every word after it is a plain one-cycle word.
            let words = started + latency + RCP_TO_CPU_DELAY - 1;
            let want = (program.at + 4 * (setup.entry + words as u32), false);
            let taken = guest.taken().map(|t| (t.epc, t.slot));
            report.check(
                format_args!("{before} words before, latency {latency}"),
                taken,
                Some(want),
            );
        }
    }
}
lanes!(
    #[ignore = "#1087 step 5a: a DMA starts at its slice's start"]
    s5a_a_dma_completes_its_latency_after_its_own_store_dynamic,
    s5a_a_dma_completes_its_latency_after_its_own_store_native,
    dma_started_inside_a_slice
);

/// The ninth word starts a cold line, so it reads its device at 9 + REFILL.
/// The masked PI event is due two cycles after the refill starts.
fn cold_read_across_an_event(lane: Lane, report: &mut Report) {
    let program = program!(XCOLD_MI, xcold_mi, xcold_mi_sparse, xcold_mi_fixed);
    let setup = Setup {
        status: 0,
        warm: 8,
        pi_latency: 11,
        ..Setup::default()
    };
    let Some(guest) = Guest::boot(lane, &program, &setup) else {
        return;
    };
    guest.arm_pi();
    guest.run_to(9 + REFILL + 1);
    let seen = t1_of_parked_guest() & InterruptSource::Pi.bit();
    report.check("MI_INTR", seen, InterruptSource::Pi.bit());
}
lanes!(
    #[ignore = "#1087 step 5a: a device read sees its slice's start"]
    s5a_a_cold_read_sees_the_event_due_in_its_refill_dynamic,
    s5a_a_cold_read_sees_the_event_due_in_its_refill_native,
    cold_read_across_an_event
);

/// VI_CURRENT at cycle 9 + REFILL, by fn64's modelled rule: the half-line of
/// the elapsed fraction of the field. A field of 525 half-lines that are short
/// enough to pass several within the refill.
fn cold_vi_current(lane: Lane, report: &mut Report) {
    let program = program!(XCOLD_VI, xcold_vi, xcold_vi_sparse, xcold_vi_fixed);
    let setup = Setup {
        status: 0,
        warm: 8,
        ..Setup::default()
    };
    let Some(guest) = Guest::boot(lane, &program, &setup) else {
        return;
    };
    let (h_sync, v_sync) = (11, 524);
    for (register, value) in [(0x0c, 0x3ff), (0x18, v_sync), (0x1c, h_sync)] {
        assert!(crate::pi::write_raw_mmio_word(VI + register, value));
    }
    let field = fn64_runtime::TvType::Ntsc
        .programmed_field_cycles(h_sync, v_sync)
        .unwrap();
    let read_at = 9 + REFILL;
    let want = (read_at * u64::from((v_sync + 1) / 2) / field * 2) as u32;
    assert!(want >= 2, "the refill must cross a line");
    guest.run_to(read_at + 1);
    report.check("VI_CURRENT", t1_of_parked_guest(), want);
}
lanes!(
    #[ignore = "#1087 step 5a: a device read sees its slice's start"]
    s5a_a_cold_vi_current_read_sees_its_own_line_dynamic,
    s5a_a_cold_vi_current_read_sees_its_own_line_native,
    cold_vi_current
);

/// UM 14.2-5: external requests are level-sensitive. Once the guest has
/// acknowledged VI, Cause.IP2 reads 0, whether or not a slice ended between.
fn masked_vi_in_cause(lane: Lane, report: &mut Report) {
    let program = program!(XACK, xack, xack_sparse, xack_fixed);
    for budget in [2, 3, 4, 5, 6, 4096] {
        let setup = Setup {
            budget,
            status: 0,
            mi_mask: InterruptSource::Vi.bit(),
            ..Setup::default()
        };
        let Some(guest) = Guest::boot(lane, &program, &setup) else {
            return;
        };
        crate::pi::raise_device_interrupt(InterruptSource::Vi);
        guest.run_to(12);
        report.check(
            format_args!("budget {budget}"),
            t1_of_parked_guest() & 1 << 10,
            0,
        );
    }
}
lanes!(
    #[ignore = "#1087 step 5a: Cause keeps IP2 until the slice ends"]
    s5a_cause_drops_ip2_when_the_guest_acknowledges_a_masked_vi_dynamic,
    s5a_cause_drops_ip2_when_the_guest_acknowledges_a_masked_vi_native,
    masked_vi_in_cause
);

/// A cart store holds the PI bus from its own cycle for one word transfer
/// (fn64's modelled duration). The read runs 48 words later. Its offset must
/// count once, wherever the store sits in the slice.
fn cart_store_at_an_offset(lane: Lane, report: &mut Report) {
    const GAP: u64 = 48;
    let program = program!(XCART, xcart, xcart_sparse, xcart_fixed);
    let mut both = [0; 2];
    for before in [0, 1, 4, 8] {
        for pulse_width in 0..32 {
            let setup = Setup {
                entry: 8 - before,
                status: 0,
                ..Setup::default()
            };
            let Some(guest) = Guest::boot(lane, &program, &setup) else {
                return;
            };
            let timing = fn64_runtime::PiDomainTiming {
                latency: 0,
                pulse_width,
                page_size: 7,
                release: 0,
            };
            with_host(|host| {
                host.device_fabric
                    .set_pi_domain_timing(fn64_runtime::PiDomain::Domain1, timing);
            });
            let busy = fn64_runtime::RcpPiTiming::direct_word_read_cycles(timing) > GAP;
            both[usize::from(busy)] += 1;
            guest.run_to(1 + u64::from(before) + GAP + 1);
            let seen = t1_of_parked_guest() & 2 != 0;
            report.check(
                format_args!("{before} words before, pulse {pulse_width}"),
                seen,
                busy,
            );
        }
    }
    assert!(
        both.iter().all(|&n| n != 0),
        "the sweep must cross the release: {both:?}"
    );
}
lanes!(
    control_a_cart_store_books_its_offset_once_dynamic,
    control_a_cart_store_books_its_offset_once_native,
    cart_store_at_an_offset
);
