//! Step 5a: plain words, stalls and device accesses, on the stepper alone. The
//! same checks wait for the lanes, which step from steps 6 and 7 on.
use super::*;

stepped!(
    s5a_an_interrupt_lands_on_its_own_word,
    sweep(
        program!(XLINE, xline, xline_sparse, xline_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: the lane does not step yet"]
    s6_an_interrupt_lands_on_its_own_word_dynamic,
    s7_an_interrupt_lands_on_its_own_word_native,
    sweep(
        program!(XLINE, xline, xline_sparse, xline_fixed),
        Source::Pi,
        WHOLE
    )
);
stepped!(
    s5a_an_interrupt_in_a_load_use_stall_lands_on_the_consumer,
    sweep(
        program!(XLOAD, xload, xload_sparse, xload_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: the lane does not step yet"]
    s6_an_interrupt_in_a_load_use_stall_lands_on_the_consumer_dynamic,
    s7_an_interrupt_in_a_load_use_stall_lands_on_the_consumer_native,
    sweep(
        program!(XLOAD, xload, xload_sparse, xload_fixed),
        Source::Pi,
        WHOLE
    )
);
stepped!(
    s5a_an_interrupt_in_a_multiply_lands_on_the_multiply,
    sweep(
        program!(XMULT, xmult, xmult_sparse, xmult_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: the lane does not step yet"]
    s6_an_interrupt_in_a_multiply_lands_on_the_multiply_dynamic,
    s7_an_interrupt_in_a_multiply_lands_on_the_multiply_native,
    sweep(
        program!(XMULT, xmult, xmult_sparse, xmult_fixed),
        Source::Pi,
        WHOLE
    )
);
stepped!(
    s5a_compare_in_a_multiply_lands_on_the_multiply,
    sweep(
        program!(XMULT, xmult, xmult_sparse, xmult_fixed),
        Source::Compare,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: the lane does not step yet"]
    s6_compare_in_a_multiply_lands_on_the_multiply_dynamic,
    s7_compare_in_a_multiply_lands_on_the_multiply_native,
    sweep(
        program!(XMULT, xmult, xmult_sparse, xmult_fixed),
        Source::Compare,
        WHOLE
    )
);
stepped!(
    s5a_compare_lands_on_its_own_plain_word,
    sweep(
        program!(XLINE, xline, xline_sparse, xline_fixed),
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
stepped!(
    s5a_a_dma_completes_its_latency_after_its_own_store,
    dma_started_inside_a_slice
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: the lane does not step yet"]
    s6_a_dma_completes_its_latency_after_its_own_store_dynamic,
    s7_a_dma_completes_its_latency_after_its_own_store_native,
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
stepped!(
    s5a_a_cold_read_sees_the_event_due_in_its_refill,
    cold_read_across_an_event
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: the lane does not step yet"]
    s6_a_cold_read_sees_the_event_due_in_its_refill_dynamic,
    s7_a_cold_read_sees_the_event_due_in_its_refill_native,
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
stepped!(
    s5a_a_cold_vi_current_read_sees_its_own_line,
    cold_vi_current
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: the lane does not step yet"]
    s6_a_cold_vi_current_read_sees_its_own_line_dynamic,
    s7_a_cold_vi_current_read_sees_its_own_line_native,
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
stepped!(
    s5a_cause_drops_ip2_when_the_guest_acknowledges_a_masked_vi,
    masked_vi_in_cause
);
lanes!(
    #[ignore = "#1087 steps 6 and 7: the lane does not step yet"]
    s6_cause_drops_ip2_when_the_guest_acknowledges_a_masked_vi_dynamic,
    s7_cause_drops_ip2_when_the_guest_acknowledges_a_masked_vi_native,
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
stepped!(
    s5a_a_cart_store_books_its_offset_once,
    cart_store_at_an_offset
);
lanes!(
    control_a_cart_store_books_its_offset_once_dynamic,
    control_a_cart_store_books_its_offset_once_native,
    cart_store_at_an_offset
);

/// The value of a register the program leaves in t1.
fn t1_after(guest: &Guest, cycle: u64) -> u32 {
    guest.run_to(cycle);
    t1_of_parked_guest()
}

/// VI_CURRENT when the field began at a cycle that is not 0.
fn cold_vi_current_of_a_later_field(lane: Lane, report: &mut Report) {
    let program = program!(XCOLD_VI, xcold_vi, xcold_vi_sparse, xcold_vi_fixed);
    let (h_sync, v_sync) = (11, 524);
    let field = fn64_runtime::TvType::Ntsc
        .programmed_field_cycles(h_sync, v_sync)
        .unwrap();
    for epoch in 1..=9 {
        let setup = Setup {
            status: 0,
            warm: 8,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        guest.run_to(epoch);
        assert_eq!(crate::sim_time(), epoch, "every word ends a step");
        for (register, value) in [(0x0c, 0x3ff), (0x18, v_sync), (0x1c, h_sync)] {
            assert!(crate::pi::write_raw_mmio_word(VI + register, value));
        }
        let elapsed = 9 + REFILL - epoch;
        let want = (elapsed * u64::from((v_sync + 1) / 2) / field * 2) as u32;
        report.check(
            format_args!("field began at {epoch}"),
            t1_after(&guest, 9 + REFILL + 1),
            want,
        );
    }
}
stepped!(
    s5a_a_cold_vi_current_read_counts_from_its_field,
    cold_vi_current_of_a_later_field
);

/// MTC0 at word 2 runs at cycle 3 and takes effect at 4. Count is then 2.
fn compare_written_by_the_guest(lane: Lane, report: &mut Report) {
    let program = program!(XCOMPARE, xcompare, xcompare_sparse, xcompare_fixed);
    for compare in 3..=5 {
        let setup = Setup {
            status: IE | IM_TIMER,
            stored: compare,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        // Word n runs at n + 1, and Count reaches the value at twice it.
        let want = program.at + 4 * (2 * compare as u32 - 1);
        report.check(
            format_args!("Compare {compare}"),
            guest.taken().map(|t| t.epc),
            Some(want),
        );
    }
}
stepped!(
    s5a_compare_written_by_the_guest_counts_from_its_own_cycle,
    compare_written_by_the_guest
);

/// Count written at cycle 3 starts at 4 and is read at 5 or, one word later, 6.
fn count_written_by_the_guest(lane: Lane, report: &mut Report) {
    let program = program!(XCOUNT, xcount, xcount_sparse, xcount_fixed);
    for entry in [0, 1] {
        let setup = Setup {
            entry,
            status: 0,
            stored: 100,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        report.check(format_args!("entry {entry}"), t1_after(&guest, 8), 100);
    }
}
stepped!(
    s5a_count_written_by_the_guest_starts_with_a_fresh_phase,
    count_written_by_the_guest
);

/// The write to Status runs at cycle 3 and opens the interrupt for the next
/// word, whatever the event's age.
fn status_opens_an_interrupt(lane: Lane, report: &mut Report) {
    let program = program!(XSTATUS, xstatus, xstatus_sparse, xstatus_fixed);
    for due in 1..=6 {
        let setup = Setup {
            status: 0,
            stored: IE | IM_RCP,
            pi_latency: due,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        guest.arm_pi();
        let want = program.at + 4 * (due.max(4) as u32 - 1);
        report.check(
            format_args!("due {due}"),
            guest.taken().map(|t| t.epc),
            Some(want),
        );
    }
}
stepped!(
    s5a_a_status_write_opens_the_interrupt_for_the_next_word,
    status_opens_an_interrupt
);

/// ERET runs at 2 and its target, word 4, at 3.
fn eret_opens_an_interrupt(lane: Lane, report: &mut Report) {
    const EXL: u64 = 2;
    let program = Program {
        words: code::XERET,
        at: PC,
        native: [Some(code::xeret), Some(code::xeret_sparse), None],
    };
    for due in 1..=6 {
        let setup = Setup {
            status: IE | IM_RCP | EXL,
            epc: u64::from(program.at + 16),
            pi_latency: due,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        guest.arm_pi();
        let want = program.at + 4 * (due.max(3) as u32 + 1);
        report.check(
            format_args!("due {due}"),
            guest.taken().map(|t| (t.epc, t.t1)),
            Some((want, 0)),
        );
    }
}
stepped!(
    s5a_eret_opens_the_interrupt_for_its_target,
    eret_opens_an_interrupt
);

/// Under HostKernel no guest handler runs: a readied thread of higher priority
/// takes the CPU at the word that would have taken the interrupt, and not in
/// the middle of its refill or of the read's bus stall. The word pays its base
/// cycle and runs later.
fn a_readied_thread_waits_for_the_word(lane: Lane, report: &mut Report) {
    thread_local! {
        static WOKEN_AT: Cell<Option<u64>> = const { Cell::new(None) };
    }
    let program = program!(XCOLD_MI, xcold_mi, xcold_mi_sparse, xcold_mi_fixed);
    let read_at = 9 + REFILL;
    let next_at = read_at
        + 1
        + u64::from(crate::pi::mmio_access_cycles(
            MI + 8,
            fn64_runtime::device::access_cost::MmioAccess::Read,
        ));
    assert!(next_at > read_at + 1, "the read must stall");
    // The stub's own slice ends at 1 and gives way by the old rule.
    for (status, due) in (2..=next_at + 1)
        .map(|due| (IE | IM_RCP, due))
        .chain([(0, 3)])
    {
        let setup = Setup {
            status,
            warm: 8,
            host_kernel: true,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        WOKEN_AT.set(None);
        let queue = fn64_runtime::RdramAddr::from_offset(0x3000);
        with_executor(|e| {
            e.create_mesg_queue(queue, 1);
            e.create_thread(3, 20, move |yielder, _| {
                let _ = yielder.suspend(fn64_runtime::Yield::BlockOnRecv {
                    mq_addr: queue,
                    may_block: true,
                });
                WOKEN_AT.set(Some(crate::sim_time()));
                let _ = yielder.suspend(fn64_runtime::Yield::StopSelf);
            });
            e.start_thread(3);
        });
        assert!(crate::run_one_step(), "the waiter parks first");
        with_executor(|e| e.set_timer(due, 0, queue, 7, 3));
        guest.run_to(next_at + 4);
        let word = match due {
            ..=8 => due,
            _ if due <= read_at => read_at,
            _ => due.max(next_at),
        };
        let want = (status != 0).then_some(word + 1);
        report.check(
            format_args!("status {status:#x}, due {due}"),
            WOKEN_AT.get(),
            want,
        );
    }
}
stepped!(
    s5a_a_readied_thread_gets_the_cpu_at_a_word,
    a_readied_thread_waits_for_the_word
);

/// A save falls between steps, never inside one, and changes nothing.
fn save_between_steps(lane: Lane, report: &mut Report) {
    use crate::save_state::{blocker, capture, LoadableState};
    let program = program!(XCOLD_MI, xcold_mi, xcold_mi_sparse, xcold_mi_fixed);
    let boot = || {
        let setup = Setup {
            warm: 8,
            pi_latency: 9 + REFILL + 1,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        guest.arm_pi();
        guest
    };
    let want = boot().taken();
    let mut inside = 0;
    for steps in 1..=12 {
        let guest = boot();
        for _ in 0..steps {
            assert!(crate::run_one_step());
        }
        if let Some(blocker) = blocker() {
            assert!(
                matches!(blocker, crate::save_state::SaveBlocker::Busy(_)),
                "{blocker:?}"
            );
            inside += 1;
            continue;
        }
        let state = capture().unwrap();
        guest.taken();
        LoadableState::decode(&state).unwrap().restore().unwrap();
        report.check(format_args!("saved after {steps}"), guest.taken(), want);
    }
    report.check("steps that end inside a refill", inside, 1);
}
stepped!(s5a_a_save_never_splits_a_step, save_between_steps);

/// A controller poll falls due inside the refill and its input is late. The
/// step waits, then goes on exactly once.
fn late_input_inside_a_step(lane: Lane, report: &mut Report) {
    use fn64_runtime::{
        bounded_input_loopback, ContInput, ControllerPollOrdinal, ControllerPort,
        ControllerPortSet, InputBundle, NetplaySessionId,
    };
    const SI: u64 = 0xffff_ffff_a480_0000;
    let program = program!(XCOLD_MI, xcold_mi, xcold_mi_sparse, xcold_mi_fixed);
    let run = |late: bool, lead: u64| {
        let setup = Setup {
            status: 0,
            warm: 8,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        let session = NetplaySessionId::from_bytes([0x87; 16]);
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let first = ControllerPollOrdinal::new(0);
        let one = std::num::NonZeroUsize::new(1).unwrap();
        let (ingress, source) = bounded_input_loopback(session, ports, one, first).unwrap();
        let _input =
            crate::AuthoritativeControllerInput::install(Box::new(source), session, ports, first)
                .unwrap();
        let submit = || {
            let input = ContInput {
                button: 0x10,
                stick_x: 1,
                stick_y: 2,
            };
            let bundle = InputBundle::try_new(session, first, [(ControllerPort::PORT_1, input)]);
            ingress.try_submit(bundle.unwrap()).unwrap();
        };
        // One read-buttons command, parsed by the write and run by the read.
        for (i, word) in [0x01_04_01_ff, 0xffff_ffff, 0xfe00_0000]
            .into_iter()
            .enumerate()
        {
            guest.put(0x8000_5000 + 4 * i as u32, word);
        }
        guest.put(0x8000_503c, 1);
        let write = |register, value| {
            assert!(crate::pi::write_raw_mmio_word(SI + register, value));
        };
        write(0, 0x5000);
        write(0x10, 0x1fc0_07c0);
        let parsed = crate::next_device_deadline().unwrap();
        crate::advance_virtual_time(parsed);
        write(0x18, 0);
        write(4, 0x1fc0_07c0);
        let due = crate::next_device_deadline().unwrap();
        // The guest's cycle 0 is `lead` cycles before the poll.
        crate::advance_virtual_time(due - lead);
        let start = crate::sim_time();
        if !late {
            submit();
        }
        let mut waits = 0;
        while crate::sim_time() < start + 9 + REFILL + 1 {
            if !crate::run_one_step() {
                assert!(crate::controller_input_wait().is_some());
                waits += 1;
                if waits == 3 {
                    submit();
                }
                assert!(waits < 10);
            }
        }
        (t1_of_parked_guest(), crate::sim_time() - start, waits != 0)
    };
    let si = InterruptSource::Si.bit();
    for lead in [10, 20, 9 + REFILL] {
        let (seen, end, _) = run(false, lead);
        report.check(format_args!("lead {lead}, SI seen"), seen & si, si);
        report.check(
            format_args!("lead {lead}, late input"),
            run(true, lead),
            (seen, end, true),
        );
    }
}
stepped!(
    s5a_late_input_holds_a_step_and_resumes_it_once,
    late_input_inside_a_step
);
