use super::*;

const START: u32 = 0x100;
const END: u32 = 0x128;
const HANDOFF_STATUS_BITS: u32 = DPC_STATUS_END_VALID | DPC_STATUS_CMD_BUSY;

fn admitted(fabric: &mut DeviceFabric<InMemoryRom, TestTiming>) -> DpcSubmission {
    fabric
        .request_dpc_submission(DpcSubmissionSource::Dmem, START, END)
        .unwrap()
        .expect("an unfrozen DPC submission is admitted")
}

fn dp_notification() -> Vec<DeviceNotification> {
    vec![DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Dp)]
}

fn retire_events(fabric: &mut DeviceFabric<InMemoryRom, TestTiming>) -> Vec<(u64, u64)> {
    fabric
        .evidence_snapshot()
        .scheduled_events
        .into_iter()
        .filter(|event| event.kind == ScheduledDeviceEventKind::DpcRetire)
        .map(|event| (event.at.get(), event.token))
        .collect()
}

/// Invariant 1: handoff clears only the fetch fence, advances CURRENT to END,
/// keeps END_VALID|CMD_BUSY, schedules the retirement at `now + latency`, and
/// a FullSync batch reserves the DP slot.
#[test]
fn handoff_completes_fetch_and_schedules_the_retirement() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.advance_to(at(10), &mut rdram).unwrap();
    let submission = admitted(&mut fabric);
    let before = fabric.snapshot();
    assert_ne!(before.dpc_status & DPC_STATUS_DMA_BUSY, 0);

    let ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(500),
            DpcRetirementCompletion::FullSync,
        )
        .unwrap();
    let after = fabric.snapshot();
    assert_eq!(after.dpc_status, before.dpc_status & !DPC_STATUS_DMA_BUSY);
    assert_eq!(after.dpc_status & HANDOFF_STATUS_BITS, HANDOFF_STATUS_BITS);
    assert_eq!(
        (after.dpc_start, after.dpc_current, after.dpc_end),
        (START, END, END)
    );
    assert_eq!(after.pending_dpc, Some(submission));
    assert_eq!(ticket.deadline(), at(510));
    assert_eq!(ticket.completion(), DpcRetirementCompletion::FullSync);
    assert_eq!(fabric.pending_dp, Some(ticket.token()));
    assert_eq!(fabric.next_deadline(), Some(at(510)));
    assert_eq!(retire_events(&mut fabric), vec![(510, ticket.token())]);
    assert!(after.dp_busy);
    assert_eq!(
        fabric.outstanding_dpc_retirement(),
        Some(PendingDpcRetirement {
            token: ticket.token(),
            deadline: at(510),
            completion: DpcRetirementCompletion::FullSync,
            redeemed: false,
        })
    );
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
}

/// Invariant 2: a NoInterrupt batch reserves nothing.
#[test]
fn no_interrupt_handoff_leaves_the_dp_slot_free() {
    let mut fabric = fabric();
    let submission = admitted(&mut fabric);
    let ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(7),
            DpcRetirementCompletion::NoInterrupt,
        )
        .unwrap();
    assert_eq!(fabric.pending_dp, None);
    fabric.preflight_dp_full_sync(Cycles::new(1)).unwrap();
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
}

/// Invariant 3: every rejection precedes mutation.
#[test]
fn rejected_handoffs_mutate_nothing() {
    let mut fabric = fabric();
    let none = fabric.evidence_snapshot();
    assert_eq!(
        fabric
            .hand_off_dpc_batch(1, Cycles::new(5), DpcRetirementCompletion::FullSync)
            .unwrap_err(),
        DeviceFault::NoPendingDpcSubmission
    );
    assert_eq!(fabric.evidence_snapshot(), none);

    let submission = admitted(&mut fabric);
    let admitted_state = fabric.evidence_snapshot();
    assert_eq!(
        fabric
            .hand_off_dpc_batch(
                submission.token + 99,
                Cycles::new(5),
                DpcRetirementCompletion::FullSync
            )
            .unwrap_err(),
        DeviceFault::StaleDpcSubmission {
            pending_token: submission.token,
            received_token: submission.token + 99,
        }
    );
    assert_eq!(fabric.evidence_snapshot(), admitted_state);

    // A plain DP owner (e.g. a raw CPU FullSync) cannot be overtaken.
    let mut busy = fabric_with_plain_dp_owner();
    let submission = admitted(&mut busy);
    let busy_state = busy.evidence_snapshot();
    assert_eq!(
        busy.hand_off_dpc_batch(
            submission.token,
            Cycles::new(5),
            DpcRetirementCompletion::FullSync
        )
        .unwrap_err(),
        DeviceFault::DpBusy
    );
    assert_eq!(busy.evidence_snapshot(), busy_state);
}

fn fabric_with_plain_dp_owner() -> DeviceFabric<InMemoryRom, TestTiming> {
    let mut fabric = fabric();
    fabric.start_dp_full_sync(Cycles::new(1_000)).unwrap();
    fabric
}

/// Invariant 4: reaching an unredeemed deadline is a loud fault with zero
/// mutation, including the clock and every earlier event.
#[test]
fn advancing_onto_an_unjoined_retirement_faults_without_mutation() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    let submission = admitted(&mut fabric);
    let ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(40),
            DpcRetirementCompletion::FullSync,
        )
        .unwrap();
    fabric.advance_to(at(39), &mut rdram).unwrap();
    let before = fabric.evidence_snapshot();
    for requested in [40, 41, 10_000] {
        assert_eq!(
            fabric.advance_to(at(requested), &mut rdram).unwrap_err(),
            DeviceFault::DpcRetirementUnjoined { deadline: at(40) }
        );
        assert_eq!(fabric.evidence_snapshot(), before);
    }
    // Committing members without redeeming is still unjoined.
    fabric.commit_dpc_submission(submission.token).unwrap();
    assert_eq!(
        fabric.advance_to(at(40), &mut rdram).unwrap_err(),
        DeviceFault::DpcRetirementUnjoined { deadline: at(40) }
    );
    fabric.redeem_dpc_retirement(ticket).unwrap();
    assert_eq!(
        fabric.advance_to(at(40), &mut rdram).unwrap(),
        dp_notification()
    );
}

/// Invariant 5: redemption requires every batch member committed.
#[test]
fn redeem_requires_committed_members() {
    let mut fabric = fabric();
    let submission = admitted(&mut fabric);
    let ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(40),
            DpcRetirementCompletion::NoInterrupt,
        )
        .unwrap();
    let before = fabric.evidence_snapshot();
    let token = ticket.token();
    assert_eq!(
        fabric.redeem_dpc_retirement(ticket).unwrap_err(),
        DeviceFault::DpcRetirementMembersUncommitted
    );
    assert_eq!(fabric.evidence_snapshot(), before);
    assert_eq!(fabric.outstanding_dpc_retirement().unwrap().token(), token);
}

/// Invariant 6: a redeemed FullSync retires exactly at its deadline -- not a
/// cycle earlier -- raising MI-DP, notifying, and freeing the DP slot.
#[test]
fn redeemed_full_sync_retires_exactly_at_the_deadline() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    let submission = admitted(&mut fabric);
    let ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(1_000),
            DpcRetirementCompletion::FullSync,
        )
        .unwrap();
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
    assert!(fabric.advance_to(at(999), &mut rdram).unwrap().is_empty());
    assert!(!fabric.interrupt_pending(InterruptSource::Dp));
    assert!(fabric.snapshot().dp_busy);
    assert_eq!(
        fabric.advance_to(at(1_000), &mut rdram).unwrap(),
        dp_notification()
    );
    assert!(fabric.interrupt_pending(InterruptSource::Dp));
    assert_eq!(fabric.pending_dp, None);
    assert_eq!(fabric.pending_dpc_retirements().count(), 0);
    assert!(!fabric.snapshot().dp_busy);
    assert_eq!(fabric.next_deadline(), None);
}

/// Invariant 7: a redeemed NoInterrupt batch retires silently.
#[test]
fn redeemed_no_interrupt_retires_without_dp() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    let submission = admitted(&mut fabric);
    let ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(3),
            DpcRetirementCompletion::NoInterrupt,
        )
        .unwrap();
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
    assert!(fabric.advance_to(at(3), &mut rdram).unwrap().is_empty());
    assert!(!fabric.interrupt_pending(InterruptSource::Dp));
    assert_eq!(fabric.pending_dpc_retirements().count(), 0);
}

/// Invariant 8: pull-in moves the event to `now + 1` only when earlier, and
/// the evidence snapshot and ticket agree on the new instant.
#[test]
fn pull_in_moves_the_retirement_to_the_next_cycle_only_when_earlier() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    let submission = admitted(&mut fabric);
    let mut ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(40_000),
            DpcRetirementCompletion::FullSync,
        )
        .unwrap();
    fabric.advance_to(at(100), &mut rdram).unwrap();
    crate::rcp_trace::start(8, 0..0, 100);
    assert_eq!(fabric.pull_in_dpc_retirement(&mut ticket).unwrap(), at(101));
    let trace = crate::rcp_trace::finish().unwrap();
    assert!(matches!(
        trace.records[0].event,
        crate::rcp_trace::Event::Pull { token, old: 40_000, new: 101 } if token == ticket.token()
    ));
    assert_eq!(ticket.deadline(), at(101));
    assert_eq!(retire_events(&mut fabric), vec![(101, ticket.token())]);
    assert_eq!(
        fabric.outstanding_dpc_retirement().unwrap().deadline(),
        at(101)
    );
    // Already at the next cycle: no change.
    assert_eq!(fabric.pull_in_dpc_retirement(&mut ticket).unwrap(), at(101));
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
    assert!(fabric.advance_to(at(100), &mut rdram).unwrap().is_empty());
    assert_eq!(
        fabric.advance_to(at(101), &mut rdram).unwrap(),
        dp_notification()
    );

    // A deadline already within one cycle is never pushed later.
    let submission = admitted(&mut fabric);
    let mut ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(1),
            DpcRetirementCompletion::NoInterrupt,
        )
        .unwrap();
    assert_eq!(fabric.pull_in_dpc_retirement(&mut ticket).unwrap(), at(102));
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
}

/// Invariant 9: cancellation withdraws the retirement and frees the DP slot;
/// a submission cancel underneath an outstanding retirement is refused, and
/// the rollback after the retirement cancel restores the fetch fence.
#[test]
fn cancel_withdraws_the_retirement_then_rolls_back_the_member() {
    let mut fabric = fabric();
    let submission = admitted(&mut fabric);
    let admitted_snapshot = fabric.snapshot();
    let ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(10),
            DpcRetirementCompletion::FullSync,
        )
        .unwrap();
    let handed_off = fabric.evidence_snapshot();
    assert_eq!(
        fabric.cancel_dpc_submission(submission.token).unwrap_err(),
        DeviceFault::DpcRetirementOutstanding
    );
    assert_eq!(fabric.evidence_snapshot(), handed_off);
    fabric.cancel_dpc_retirement(ticket).unwrap();
    assert_eq!(fabric.pending_dp, None);
    assert_eq!(fabric.next_deadline(), None);
    fabric.cancel_dpc_submission(submission.token).unwrap();
    let rolled_back = fabric.snapshot();
    assert_eq!(rolled_back.pending_dpc, None);
    assert_eq!(rolled_back.dpc_current, 0);
    assert_eq!(rolled_back.dpc_status & DPC_STATUS_DMA_BUSY, 0);
    assert_ne!(admitted_snapshot.dpc_status & DPC_STATUS_DMA_BUSY, 0);
}

/// Invariant 10: a second handoff while a ticket is outstanding is refused;
/// after redemption a later FullSync queues behind the redeemed predecessor,
/// inherits the DP slot when it fires, and both fire in order.
#[test]
fn a_later_full_sync_queues_behind_a_redeemed_predecessor() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    let first = admitted(&mut fabric);
    let mut first_ticket = fabric
        .hand_off_dpc_batch(
            first.token,
            Cycles::new(500),
            DpcRetirementCompletion::FullSync,
        )
        .unwrap();
    assert_eq!(
        fabric
            .hand_off_dpc_batch(
                first.token,
                Cycles::new(600),
                DpcRetirementCompletion::FullSync
            )
            .unwrap_err(),
        DeviceFault::DpcRetirementOutstanding
    );
    fabric.commit_dpc_submission(first.token).unwrap();
    assert_eq!(
        fabric.pull_in_dpc_retirement(&mut first_ticket).unwrap(),
        at(1)
    );
    fabric.redeem_dpc_retirement(first_ticket).unwrap();

    let second = admitted(&mut fabric);
    let second_ticket = fabric
        .hand_off_dpc_batch(
            second.token,
            Cycles::new(2),
            DpcRetirementCompletion::FullSync,
        )
        .unwrap();
    let first_token = fabric.pending_dp.unwrap();
    assert_ne!(first_token, second_ticket.token());
    assert_eq!(fabric.pending_dpc_retirements().count(), 2);

    assert_eq!(
        fabric.advance_to(at(1), &mut rdram).unwrap(),
        dp_notification()
    );
    assert_eq!(fabric.pending_dp, Some(second_ticket.token()));
    fabric.clear_interrupt(InterruptSource::Dp);
    fabric.commit_dpc_submission(second.token).unwrap();
    fabric.redeem_dpc_retirement(second_ticket).unwrap();
    assert_eq!(
        fabric.advance_to(at(2), &mut rdram).unwrap(),
        dp_notification()
    );
    assert_eq!(fabric.pending_dp, None);
    assert_eq!(fabric.pending_dpc_retirements().count(), 0);
}

/// Invariant 11: a stale ticket from another fabric is refused.
#[test]
fn a_ticket_names_exactly_its_own_retirement() {
    let mut fabric_a = fabric();
    let mut fabric_b = fabric();
    let submission = admitted(&mut fabric_a);
    let ticket = fabric_a
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(9),
            DpcRetirementCompletion::NoInterrupt,
        )
        .unwrap();
    let token = ticket.token();
    assert_eq!(
        fabric_b.cancel_dpc_retirement(ticket).unwrap_err(),
        DeviceFault::UnknownDpcRetirement { token }
    );
}

#[test]
fn dpc_run_flags_hold_until_full_sync_including_empty_end() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    assert_eq!(fabric.read_mmio(DPC_STATUS_REG).unwrap(), 0x80);
    fabric.write_mmio(DPC_STATUS_REG, 2).unwrap();
    fabric.write_mmio(DPC_START_REG, START).unwrap();
    fabric.write_mmio(DPC_END_REG, START).unwrap();
    assert_eq!(fabric.read_mmio(DPC_STATUS_REG).unwrap(), 0xa9);
    for (deadline, completion, expected) in [
        (10, DpcRetirementCompletion::NoInterrupt, 0xa9),
        (20, DpcRetirementCompletion::FullSync, 0x81),
    ] {
        let submission = admitted(&mut fabric);
        let ticket = fabric
            .hand_off_dpc_batch(submission.token, Cycles::new(10), completion)
            .unwrap();
        fabric.commit_dpc_submission(submission.token).unwrap();
        fabric.redeem_dpc_retirement(ticket).unwrap();
        fabric.advance_to(at(deadline), &mut rdram).unwrap();
        assert_eq!(fabric.read_mmio(DPC_STATUS_REG).unwrap(), expected);
    }
}

#[test]
fn dpc_run_flags_survive_an_earlier_sync_and_clear_on_plain_dp_completion() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    for (latency, completion) in [
        (10, DpcRetirementCompletion::FullSync),
        (20, DpcRetirementCompletion::NoInterrupt),
    ] {
        let submission = admitted(&mut fabric);
        let ticket = fabric
            .hand_off_dpc_batch(submission.token, Cycles::new(latency), completion)
            .unwrap();
        fabric.commit_dpc_submission(submission.token).unwrap();
        fabric.redeem_dpc_retirement(ticket).unwrap();
    }
    for deadline in [10, 20] {
        fabric.advance_to(at(deadline), &mut rdram).unwrap();
        assert_eq!(fabric.read_mmio(DPC_STATUS_REG).unwrap(), 0xa9);
    }
    fabric.start_dp_full_sync(Cycles::new(10)).unwrap();
    fabric.advance_to(at(30), &mut rdram).unwrap();
    assert_eq!(fabric.read_mmio(DPC_STATUS_REG).unwrap(), 0x81);
}

#[test]
fn early_publications_schedule_redeem_and_trap_if_unjoined() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    let submission = admitted(&mut fabric);
    let ticket = fabric
        .hand_off_dpc_batch_with_publications(
            submission.token,
            Cycles::new(50),
            DpcRetirementCompletion::FullSync,
            &[Cycles::new(10), Cycles::new(30)],
        )
        .unwrap();

    let dpc_events: Vec<_> = fabric
        .scheduled_events()
        .filter(|e| {
            matches!(
                e.kind,
                ScheduledDeviceEventKind::DpcPublish | ScheduledDeviceEventKind::DpcRetire
            )
        })
        .map(|e| (e.at.get(), e.kind))
        .collect();
    assert_eq!(
        dpc_events,
        [
            (10, ScheduledDeviceEventKind::DpcPublish),
            (30, ScheduledDeviceEventKind::DpcPublish),
            (50, ScheduledDeviceEventKind::DpcRetire),
        ]
    );
    assert!(fabric.save_blocker().is_some());

    // Advancing onto an unredeemed DpcPublish traps loudly without mutation.
    assert_eq!(
        fabric.advance_to(at(10), &mut rdram).unwrap_err(),
        DeviceFault::DpcRetirementUnjoined { deadline: at(10) }
    );
    assert_eq!(fabric.now(), at(0));

    // Redeeming run 0 allows advancing past 10 without raising DP or clearing CMD_BUSY.
    fabric.redeem_dpc_publication(&ticket, 0).unwrap();
    assert!(fabric.advance_to(at(10), &mut rdram).unwrap().is_empty());
    assert!(!fabric.interrupt_pending(InterruptSource::Dp));
    assert_eq!(
        fabric.snapshot().dpc_status & HANDOFF_STATUS_BITS,
        HANDOFF_STATUS_BITS
    );
    assert!(fabric.save_blocker().is_some());

    // Unredeemed run 1 still traps at 30.
    assert_eq!(
        fabric.advance_to(at(30), &mut rdram).unwrap_err(),
        DeviceFault::DpcRetirementUnjoined { deadline: at(30) }
    );
    fabric.redeem_dpc_publication(&ticket, 1).unwrap();
    assert!(fabric.advance_to(at(30), &mut rdram).unwrap().is_empty());
    assert!(!fabric.interrupt_pending(InterruptSource::Dp));

    // Commit member + redeem retirement -> fires FullSync at 50.
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
    assert_eq!(
        fabric.advance_to(at(50), &mut rdram).unwrap(),
        dp_notification()
    );
    assert!(fabric.interrupt_pending(InterruptSource::Dp));
    assert_eq!(fabric.save_blocker(), None);
}

#[test]
fn pull_in_and_cancel_clear_remaining_early_publications() {
    // Pull-in removes unredeemed DpcPublish events so LaterGraphics can retire cleanly.
    {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(64);
        let submission = admitted(&mut fabric);
        let mut ticket = fabric
            .hand_off_dpc_batch_with_publications(
                submission.token,
                Cycles::new(50),
                DpcRetirementCompletion::FullSync,
                &[Cycles::new(10), Cycles::new(30)],
            )
            .unwrap();
        fabric.redeem_dpc_publication(&ticket, 0).unwrap();
        fabric.advance_to(at(15), &mut rdram).unwrap();
        fabric.commit_dpc_submission(submission.token).unwrap();
        assert_eq!(fabric.pull_in_dpc_retirement(&mut ticket).unwrap(), at(16));
        fabric.redeem_dpc_retirement(ticket).unwrap();
        assert_eq!(
            fabric.advance_to(at(16), &mut rdram).unwrap(),
            dp_notification()
        );
        assert!(fabric.next_deadline().is_none());
    }

    // Cancel removes all unredeemed DpcPublish events cleanly.
    {
        let mut fabric = fabric();
        let submission = admitted(&mut fabric);
        let ticket = fabric
            .hand_off_dpc_batch_with_publications(
                submission.token,
                Cycles::new(50),
                DpcRetirementCompletion::FullSync,
                &[Cycles::new(10), Cycles::new(30)],
            )
            .unwrap();
        fabric.cancel_dpc_retirement(ticket).unwrap();
        fabric.cancel_dpc_submission(submission.token).unwrap();
        assert!(fabric.next_deadline().is_none());
        assert_eq!(fabric.save_blocker(), None);
    }
}

#[test]
fn has_pending_event_before_unjoined_dpc_at_distinguishes_tie_order() {
    // PI queued BEFORE DpcPublish at the same cycle -> true.
    {
        let mut fabric = fabric();
        fabric
            .start_pi_dma(PiDmaRequest {
                direction: DmaDirection::ToRdram,
                dram_addr: RdramAddr::from_offset(0),
                device: PiDeviceAddress::RomOffset(0),
                len: 8,
            })
            .unwrap();
        let pi_at = fabric.next_deadline().unwrap();
        let submission = admitted(&mut fabric);
        let _ticket = fabric
            .hand_off_dpc_batch_with_publications(
                submission.token,
                Cycles::new(pi_at.get() + 20),
                DpcRetirementCompletion::FullSync,
                &[Cycles::new(pi_at.get())],
            )
            .unwrap();
        assert!(fabric.has_pending_event_before_unjoined_dpc_at(pi_at));
    }

    // DpcPublish queued BEFORE PI at the same cycle -> false.
    {
        let mut fabric = fabric();
        let submission = admitted(&mut fabric);
        let _ticket = fabric
            .hand_off_dpc_batch_with_publications(
                submission.token,
                Cycles::new(50),
                DpcRetirementCompletion::FullSync,
                &[Cycles::new(10)],
            )
            .unwrap();
        // FixedPiTiming(10) in `fabric()` schedules PI at 10 with a higher token.
        fabric
            .start_pi_dma(PiDmaRequest {
                direction: DmaDirection::ToRdram,
                dram_addr: RdramAddr::from_offset(0),
                device: PiDeviceAddress::RomOffset(0),
                len: 8,
            })
            .unwrap();
        assert!(!fabric.has_pending_event_before_unjoined_dpc_at(at(10)));
    }
}
