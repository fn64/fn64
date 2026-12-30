use super::*;

#[test]
fn executor_defaults_to_host_kernel_authority() {
    let executor = Executor::new();
    assert_eq!(
        executor.kernel_authority_evidence_snapshot(),
        KernelAuthorityEvidenceSnapshot::HostKernel
    );
    assert_eq!(
        executor.control_evidence_snapshot().kernel_authority,
        KernelAuthorityEvidenceSnapshot::HostKernel
    );
}

#[test]
fn guest_kernel_authority_is_selected_only_at_construction() {
    let executor = Executor::new_with_kernel_authority(KernelAuthority::guest_kernel());
    assert_eq!(
        executor.kernel_authority_evidence_snapshot(),
        KernelAuthorityEvidenceSnapshot::GuestKernel
    );
    assert_eq!(
        executor.control_evidence_snapshot().kernel_authority,
        KernelAuthorityEvidenceSnapshot::GuestKernel
    );
}

fn read_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[test]
fn peek_next_priority_distinguishes_work_from_the_idle_thread() {
    let mut exec = Executor::new();
    exec.create_thread(1, crate::thread::OS_PRIORITY_IDLE, |_yielder, _resume| {});
    exec.create_thread(2, 10, |_yielder, _resume| {});
    exec.start_thread(1);
    exec.start_thread(2);

    assert_eq!(exec.peek_next_priority(), Some(10));
    assert!(exec.run_one_step());
    assert_eq!(
        exec.peek_next_priority(),
        Some(crate::thread::OS_PRIORITY_IDLE)
    );
}

#[test]
fn starting_an_already_runnable_thread_leaves_it_scheduled_once() {
    let resumes = std::rc::Rc::new(std::cell::Cell::new(0u32));
    let seen = std::rc::Rc::clone(&resumes);
    let mut exec = Executor::new();
    exec.create_thread(3, 10, move |yielder, _resume| {
        seen.set(seen.get() + 1);
        yielder.suspend(Yield::PauseSelf);
        seen.set(seen.get() + 1);
    });
    assert!(exec.start_thread(3));
    assert!(!exec.start_thread(3), "a second start schedules nothing");

    assert!(exec.run_one_step());
    assert!(exec.run_one_step());
    assert_eq!(resumes.get(), 2);
    assert_eq!(exec.peek_next_priority(), None);
}

#[test]
fn starting_a_blocked_thread_leaves_it_waiting() {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x100);
    exec.create_mesg_queue(queue, 1);
    exec.create_thread(4, 10, move |yielder, _resume| {
        yielder.suspend(Yield::BlockOnRecv {
            mq_addr: queue,
            may_block: true,
        });
    });
    exec.start_thread(4);
    assert!(exec.run_one_step());
    assert_eq!(exec.peek_next_priority(), None);

    assert!(!exec.start_thread(4));
    assert_eq!(exec.peek_next_priority(), None, "the waiter stays parked");
}

#[test]
#[should_panic(expected = "was destroyed or returned")]
fn starting_a_dead_thread_stays_loud() {
    let mut exec = Executor::new();
    exec.create_thread(5, 10, |_yielder, _resume| {});
    exec.start_thread(5);
    assert!(exec.run_one_step());
    exec.start_thread(5);
}

#[test]
fn has_started_guest_thread_tracks_bootstrap_handoff() {
    let mut exec = Executor::new();
    exec.create_thread(0, crate::BOOTSTRAP_THREAD_PRIORITY, |yielder, _| {
        yielder.suspend(Yield::PauseSelf);
    });
    exec.start_thread(0);
    assert!(
        !exec.has_started_guest_thread(),
        "bootstrap thread alone must not count as a started guest OSThread"
    );
    assert!(!crate::is_idle_drain_priority(
        crate::BOOTSTRAP_THREAD_PRIORITY,
        exec.has_started_guest_thread(),
    ));

    // Creating a stopped thread does not count as handoff until osStartThread.
    exec.create_thread(1, crate::OS_PRIORITY_IDLE, |_yielder, _resume| {});
    assert!(!exec.has_started_guest_thread());

    exec.start_thread(1);
    assert!(
        exec.has_started_guest_thread(),
        "starting a thread at >= OS_PRIORITY_IDLE marks bootstrap handoff"
    );
    assert!(crate::is_idle_drain_priority(
        crate::BOOTSTRAP_THREAD_PRIORITY,
        exec.has_started_guest_thread(),
    ));
}

#[test]
fn run_one_step_records_its_exact_resume_and_yield_boundary() {
    let mut exec = Executor::new();
    exec.arm_yield_census_for_test();
    exec.create_thread(7, 10, |yielder, first| {
        assert_eq!(first, Resume::Start);
        assert_eq!(yielder.suspend(Yield::PauseSelf), Resume::Continue);
    });
    exec.start_thread(7);

    assert!(exec.run_one_step());
    assert!(exec.run_one_step());

    let crate::ExecutorYieldCensusSnapshot::Armed(report) = exec.yield_census_snapshot() else {
        panic!("test-armed executor census reported unarmed");
    };
    assert_eq!(report.total_resumes, 2);
    assert_eq!(report.threads.len(), 1);
    assert_eq!(report.threads[0].thread, 7);
    assert_eq!(report.threads[0].resumes, [1, 1, 0, 0, 0]);
    assert_eq!(report.threads[0].yields, [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(report.threads[0].returns, 1);
}

/// Regression: the guest's rdram `OSMesgQueue` struct
/// (`validCount`@0x08, `first`@0x0C, `msgCount`@0x10) MUST be kept in
/// sync with the executor's authoritative `MesgQueue` after creation and
/// every mutation. Guest code reads those fields DIRECTLY via
/// `MQ_GET_COUNT`/`MQ_IS_FULL` (e.g. `IrqMgr_SendMesgToClients`'s
/// `MQ_IS_FULL(client->queue)` gate). Before this fix, the struct stayed
/// zero-initialized, so `MQ_IS_FULL` = `0 >= 0` = ALWAYS TRUE, silently
/// dropping every VI-retrace forward to the OoT scheduler and freezing
/// boot at exactly 1 framebuffer swap.
///
/// Distinguishable values chosen so a regression can't pass by accident:
/// capacity 5 (not 0/1), and a partial fill of 3 (not 0, not full).
#[test]
fn queue_struct_mirrored_into_rdram_on_create_and_send() {
    // A queue at a byte offset with room for the 0x18-byte struct.
    const Q_OFF: u32 = 0x1000;
    const CAPACITY: usize = 5;
    let mut rdram = vec![0u8; 0x2000];

    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base(rdram.as_mut_ptr()) };

    let q = RdramAddr::from_offset(Q_OFF);
    exec.create_mesg_queue(q, CAPACITY);

    // After creation: validCount==0, first==0, msgCount==capacity.
    let base = Q_OFF as usize;
    assert_eq!(read_i32(&rdram, base + 0x08), 0, "validCount after create");
    assert_eq!(read_i32(&rdram, base + 0x0C), 0, "first after create");
    assert_eq!(
        read_i32(&rdram, base + 0x10),
        CAPACITY as i32,
        "msgCount after create MUST equal capacity, else MQ_IS_FULL reads garbage"
    );

    // Post three messages via the external/timer path (no blocked
    // receiver), then confirm validCount tracked each enqueue -- 3, a
    // value distinct from 0 (empty) and 5 (full).
    for msg in [0x11u32, 0x22, 0x33] {
        exec.inject_event(ExternalEvent::DirectPost { queue_addr: q, msg });
    }
    assert_eq!(
        read_i32(&rdram, base + 0x08),
        3,
        "validCount MUST mirror the 3 enqueued messages (so MQ_GET_COUNT/MQ_IS_FULL are correct)"
    );
    assert_eq!(
        read_i32(&rdram, base + 0x10),
        CAPACITY as i32,
        "msgCount stays capacity"
    );
    // MQ_IS_FULL semantics the guest computes: validCount >= msgCount.
    assert!(
        read_i32(&rdram, base + 0x08) < read_i32(&rdram, base + 0x10),
        "a partially-filled queue MUST NOT read as full (the bug: it always did)"
    );
}

/// Regression: a queue the guest NEVER passed to `osCreateMesgQueue` (a
/// bzero'd `OSMesgQueue` struct used directly) must behave as a real
/// zero-capacity queue: NOBLOCK send finds it full (dropped), NOBLOCK recv
/// finds it empty (would-block) -- BOTH returning the -1 the guest relies
/// on. OoT's audio driver depends on exactly this for
/// `gAudioCtx.asyncLoadUnkMediumQueue`, which the decomp never creates and
/// only ever NOBLOCK-sends/recvs (`audio/internal/load.c:1652,1717-1718`).
///
/// Fail-against-bug: before the `queue_mut` lazy-zero-capacity fix, the
/// FIRST touch of such a queue PANICKED ("used before osCreateMesgQueue"),
/// aborting the whole boot at ~VI swap 2 the moment the (newly un-stubbed)
/// audio load path ran. This test would have panicked instead of asserting.
#[test]
fn untracked_queue_behaves_as_zero_capacity_not_a_panic() {
    let mut exec = Executor::new();
    // A queue address that was NEVER created via osCreateMesgQueue.
    let q = RdramAddr::from_offset(0x4321);

    // NOBLOCK send: a zero-capacity queue is always full -> dropped, not a
    // panic, not a fake "delivered".
    assert_eq!(
        exec.send_mesg(0, q, 0xDEAD, /* blocking */ false),
        SendMesgOutcome::DroppedWouldBlock,
        "NOBLOCK send to an untracked (bzero'd) queue must report full/dropped (guest -1)"
    );

    // NOBLOCK recv: a zero-capacity queue is always empty -> would-block.
    assert_eq!(
        exec.recv_mesg(0, q, /* blocking */ false),
        RecvMesgOutcome::WouldBlock,
        "NOBLOCK recv from an untracked (bzero'd) queue must report empty (guest -1)"
    );

    // The lazy install must be genuinely zero-capacity, so it can never
    // silently accept a message a real bzero'd queue would have rejected.
    assert_eq!(
        exec.queue_capacity(q),
        0,
        "untracked queue must be zero-capacity"
    );
}

fn write_i32(buf: &mut [u8], off: usize, value: i32) {
    buf[off..off + 4].copy_from_slice(&value.to_ne_bytes());
}

/// A queue built by a guest-run `osCreateMesgQueue` copy (the host shim never
/// saw it) holds its capacity in the struct's `msgCount`. An event posted
/// before any receiver blocks must be queued there, not dropped against an
/// assumed zero capacity -- the dropped OS_EVENT_SI that left controller init
/// waiting forever.
#[test]
fn guest_created_queue_adopts_its_msgcount_and_keeps_an_early_post() {
    const Q_OFF: usize = 0x1000;
    let mut rdram = vec![0u8; 0x2000];
    write_i32(&mut rdram, Q_OFF + 0x10, 8);

    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };
    let q = RdramAddr::from_offset(Q_OFF as u32);

    exec.inject_event(ExternalEvent::DirectPost { queue_addr: q, msg: 0x5A });

    assert_eq!(exec.queue_capacity(q), 8, "capacity comes from the guest msgCount");
    assert_eq!(read_i32(&rdram, Q_OFF + 0x08), 1, "validCount mirrors the queued post");
    assert_eq!(read_i32(&rdram, Q_OFF + 0x10), 8, "msgCount is left as the guest set it");
    assert_eq!(
        exec.recv_mesg(0, q, /* blocking */ false),
        RecvMesgOutcome::Delivered(0x5A),
        "the post made before the receiver arrived is still there"
    );
}

/// A guest queue drained by guest-run libultra keeps its ring head where the
/// last receive left it; adoption must not rewind `first` to zero.
#[test]
fn adopted_queue_keeps_the_guest_ring_head() {
    const Q_OFF: usize = 0x1000;
    let mut rdram = vec![0u8; 0x2000];
    write_i32(&mut rdram, Q_OFF + 0x0C, 3);
    write_i32(&mut rdram, Q_OFF + 0x10, 4);
    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };
    let q = RdramAddr::from_offset(Q_OFF as u32);

    assert_eq!(
        exec.recv_mesg(0, q, /* blocking */ false),
        RecvMesgOutcome::WouldBlock
    );
    assert_eq!(read_i32(&rdram, Q_OFF + 0x0C), 3, "first is not rewound");
    exec.inject_event(ExternalEvent::DirectPost { queue_addr: q, msg: 0x11 });
    exec.inject_event(ExternalEvent::DirectPost { queue_addr: q, msg: 0x22 });
    assert_eq!(read_i32(&rdram, Q_OFF + 0x0C), 3);
    assert_eq!(read_i32(&rdram, Q_OFF + 0x08), 2);
    for expected in [0x11, 0x22] {
        assert_eq!(
            exec.recv_mesg(0, q, false),
            RecvMesgOutcome::Delivered(expected)
        );
    }
    assert_eq!(read_i32(&rdram, Q_OFF + 0x0C), 1, "the head wraps past the ring end");
}

/// The SI/PFS completion preflight sees a guest-created queue before any send
/// or receive has touched it, and still reports a bzero'd one as never created.
#[test]
fn queue_activity_adopts_a_guest_created_queue_but_not_a_bzeroed_one() {
    let mut rdram = vec![0u8; 0x2000];
    write_i32(&mut rdram, 0x1000 + 0x10, 2);
    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };

    let created = exec
        .queue_activity(RdramAddr::from_offset(0x1000))
        .expect("a guest-created queue is initialized");
    assert_eq!((created.capacity, created.valid_count), (2, 0));
    assert_eq!(exec.queue_activity(RdramAddr::from_offset(0x1800)), None);
    assert_eq!(
        exec.queue_valid_count(RdramAddr::from_offset(0x1800)),
        None,
        "the preflight does not install a queue for a never-created struct"
    );
}

#[test]
#[should_panic(expected = "runs past the 0x2000-byte RDRAM allocation")]
fn untracked_queue_past_the_rdram_end_traps() {
    let mut rdram = vec![0u8; 0x2000];
    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };
    exec.recv_mesg(0, RdramAddr::from_offset(0x1ff0), false);
}

#[test]
#[should_panic(expected = "is not word-aligned")]
fn untracked_queue_at_an_unaligned_address_traps() {
    let mut rdram = vec![0u8; 0x2000];
    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };
    exec.recv_mesg(0, RdramAddr::from_offset(0x1002), false);
}

#[test]
#[should_panic(expected = "has first 4 outside its 4-message ring")]
fn untracked_queue_with_a_corrupt_ring_head_traps() {
    let mut rdram = vec![0u8; 0x2000];
    write_i32(&mut rdram, 0x1000 + 0x0C, 4);
    write_i32(&mut rdram, 0x1000 + 0x10, 4);
    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };
    exec.recv_mesg(0, RdramAddr::from_offset(0x1000), false);
}

/// A bzero'd struct in registered RDRAM still reads `msgCount == 0` and stays
/// zero-capacity.
#[test]
fn bzeroed_queue_in_rdram_stays_zero_capacity() {
    let mut rdram = vec![0u8; 0x2000];
    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };
    let q = RdramAddr::from_offset(0x1000);

    assert_eq!(
        exec.send_mesg(0, q, 0xDEAD, /* blocking */ false),
        SendMesgOutcome::DroppedWouldBlock
    );
    assert_eq!(exec.queue_capacity(q), 0);
}

#[test]
#[should_panic(expected = "already holds 2 guest-queued message(s)")]
fn untracked_queue_holding_guest_messages_traps() {
    const Q_OFF: usize = 0x1000;
    let mut rdram = vec![0u8; 0x2000];
    write_i32(&mut rdram, Q_OFF + 0x08, 2);
    write_i32(&mut rdram, Q_OFF + 0x10, 4);
    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };
    exec.recv_mesg(0, RdramAddr::from_offset(Q_OFF as u32), false);
}

#[test]
#[should_panic(expected = "has msgCount -1")]
fn untracked_queue_with_a_corrupt_msgcount_traps() {
    const Q_OFF: usize = 0x1000;
    let mut rdram = vec![0u8; 0x2000];
    write_i32(&mut rdram, Q_OFF + 0x10, -1);
    let mut exec = Executor::new();
    unsafe { exec.set_rdram_base_with_len(rdram.as_mut_ptr(), rdram.len()) };
    exec.recv_mesg(0, RdramAddr::from_offset(Q_OFF as u32), false);
}

/// Without a registered rdram base (unit-test executors that never boot a
/// real rdram), the mirror is a safe no-op -- never a null deref.
#[test]
fn mirror_is_noop_without_rdram_base() {
    let mut exec = Executor::new();
    let q = RdramAddr::from_offset(0x2000);
    exec.create_mesg_queue(q, 4); // must not panic / deref null
    exec.inject_event(ExternalEvent::DirectPost {
        queue_addr: q,
        msg: 1,
    });
    assert_eq!(exec.queue_capacity(q), 4);
}

#[test]
fn cp0_count_runs_at_half_cpu_rate_and_compare_latches_ip7() {
    let mut exec = Executor::new();
    exec.set_cp0_count(0xFFFF_FFFE);
    exec.write_cp0_compare(0);

    exec.advance_time(1);
    assert_eq!(exec.cp0_count(), 0xFFFF_FFFE);
    assert_eq!(exec.cp0_count_phase(), 1);
    assert!(!exec.cp0_timer_pending());
    exec.advance_time(2);
    assert_eq!(exec.cp0_count(), 0xFFFF_FFFF);
    assert_eq!(exec.cp0_count_phase(), 0);
    assert!(!exec.cp0_timer_pending());
    exec.advance_time(4);
    assert_eq!(exec.cp0_count(), 0);
    assert_eq!(exec.cp0_count_phase(), 0);
    assert!(exec.cp0_timer_pending());

    exec.write_cp0_compare(0x1234_5678);
    assert_eq!(exec.cp0_compare(), 0x1234_5678);
    assert!(!exec.cp0_timer_pending());
}

#[test]
fn clock_oracle_session_teardown_discards_a_held_write() {
    let mut exec = Executor::new();
    exec.defer_cp0_write(Cp0TimingWrite::Compare(4), 3, 6);
    exec.advance_clock_to(4);
    exec.preflight_session_teardown();
    // Preflight alone must leave the live session and save refusal intact.
    assert_eq!(
        exec.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::UncommittedTimeTarget(
            crate::EmulatedInstant::new(9)
        ))
    );
    // SAFETY: this executor has no threads or pointers into coroutine stacks.
    unsafe { exec.teardown_and_reset() };
    assert_eq!(
        exec.control_evidence_snapshot(),
        Executor::new().control_evidence_snapshot()
    );
    assert!(exec.pending_cp0_write.is_none());
}

#[test]
fn clock_oracle_process_exit_discards_a_held_write() {
    let mut exec = Executor::new();
    exec.defer_cp0_write(Cp0TimingWrite::Compare(4), 3, 6);
    exec.advance_clock_to(4);
    assert_eq!(exec.prepare_process_exit().threads, 0);
    assert!(exec.pending_cp0_write.is_none());
    assert_eq!(
        (exec.sim_time(), exec.cp0_count(), exec.cp0_compare()),
        (4, 2, 0)
    );
}

#[test]
#[should_panic(expected = "UncommittedTimeTarget")]
fn clock_oracle_teardown_still_rejects_an_unclaimed_checkpoint() {
    let mut exec = Executor::new();
    exec.defer_cp0_write(Cp0TimingWrite::Compare(4), 3, 6);
    exec.pending_time_target = Some(crate::EmulatedInstant::new(9));
    exec.preflight_session_teardown();
}

#[test]
#[should_panic(expected = "RunQueueUnknownThread")]
fn clock_oracle_held_write_does_not_hide_scheduler_corruption_on_exit() {
    let mut exec = Executor::new();
    exec.defer_cp0_write(Cp0TimingWrite::Compare(4), 3, 6);
    exec.advance_clock_to(4);
    exec.run_queue.push(17);
    exec.prepare_process_exit();
}

#[test]
fn clock_oracle_intermediate_deadlines_observe_the_old_cp0_clock() {
    for write in [Cp0TimingWrite::Count(u32::MAX), Cp0TimingWrite::Compare(4)] {
        let mut exec = Executor::new();
        exec.write_cp0_compare(2);
        exec.defer_cp0_write(write, 3, 6);
        for at in [1, 3, 4, 8, 8] {
            exec.advance_clock_to(at);
            assert_eq!(exec.cp0_count(), (at / 2) as u32);
            assert_eq!(exec.cp0_count_phase(), (at & 1) as u8);
            assert_eq!(exec.cp0_compare(), 2);
            assert_eq!(exec.cp0_timer_pending(), at >= 4);
            assert_eq!(
                exec.validate_control_evidence_invariants(),
                Err(ExecutorControlInvariantError::UncommittedTimeTarget(
                    crate::EmulatedInstant::new(9)
                ))
            );
        }
        exec.advance_clock_to(9);
        assert_eq!(exec.validate_control_evidence_invariants(), Ok(()));
        let expected = match write {
            Cp0TimingWrite::Count(_) => (u32::MAX, 0, 2, true, 15),
            Cp0TimingWrite::Compare(_) => (4, 1, 4, false, 8 + (1u64 << 33)),
        };
        assert_eq!(
            (
                exec.cp0_count(),
                exec.cp0_count_phase(),
                exec.cp0_compare(),
                exec.cp0_timer_pending(),
                exec.cp0_compare_match_instant().get(),
            ),
            expected
        );
        exec.advance_clock_to(11);
        assert_eq!(exec.cp0_count(), expected.0.wrapping_add(1));
    }
}

#[test]
fn boot_clock_restore_retains_captured_compare_latch() {
    let mut exec = Executor::new();
    exec.restore_cp0_clock(0x1234_5678, 0x9abc_def0, true);
    assert_eq!(exec.cp0_count(), 0x1234_5678);
    assert_eq!(exec.cp0_compare(), 0x9abc_def0);
    assert!(exec.cp0_timer_pending());
}

#[test]
fn split_cp0_count_advances_preserve_the_odd_cycle_phase() {
    let mut split = Executor::new();
    split.advance_time(1);
    split.advance_time(3);
    split.advance_time(7);

    let mut combined = Executor::new();
    combined.advance_time(7);
    assert_eq!(split.cp0_count(), combined.cp0_count());
    assert_eq!(split.cp0_count(), 3);
}

#[test]
fn executor_delivers_start_once_then_continue_after_pause() {
    let inputs = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed = inputs.clone();
    let mut exec = Executor::new();
    exec.create_thread(1, 1, move |yielder, first| {
        observed.borrow_mut().push(first);
        let resumed = yielder.suspend(Yield::PauseSelf);
        observed.borrow_mut().push(resumed);
    });
    exec.start_thread(1);

    assert!(exec.run_one_step());
    assert_eq!(&*inputs.borrow(), &[Resume::Start]);
    assert!(exec.run_one_step());
    assert_eq!(&*inputs.borrow(), &[Resume::Start, Resume::Continue]);
    assert!(exec.is_thread_dead(1));
}

/// Exact interleaving regression: A blocks receiving, B destroys A, then
/// a host event posts to the queue. The post must enqueue normally; it
/// must not pop A's stale waiter id and revive the destroyed coroutine.
#[test]
fn destroyed_blocked_receiver_cannot_be_revived_by_a_later_post() {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x3000);
    exec.create_mesg_queue(queue, 1);
    exec.create_thread(1, 1, move |yielder, _| {
        let _ = yielder.suspend(Yield::BlockOnRecv {
            mq_addr: queue,
            may_block: true,
        });
    });
    exec.start_thread(1);
    assert!(exec.run_one_step());

    exec.destroy_thread(1);
    exec.inject_event(ExternalEvent::DirectPost {
        queue_addr: queue,
        msg: 0xABCD,
    });

    assert!(exec.is_thread_dead(1));
    assert_eq!(exec.peek_next_thread(), None);
    assert_eq!(
        exec.recv_mesg(99, queue, false),
        RecvMesgOutcome::Delivered(0xABCD)
    );
}

/// Exact interleaving regression: A blocks jamming into a full queue, B
/// stops A, then B receives and frees a slot. The receive must not replay
/// A's removed blocked operation or make A runnable again.
#[test]
fn stopped_blocked_sender_cannot_be_revived_when_space_frees() {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x4000);
    exec.create_mesg_queue(queue, 1);
    exec.inject_event(ExternalEvent::DirectPost {
        queue_addr: queue,
        msg: 0x1111,
    });
    exec.create_thread(1, 1, move |yielder, _| {
        let _ = yielder.suspend(Yield::BlockOnSend {
            mq_addr: queue,
            msg: 0x2222,
            may_block: true,
            jam: true,
        });
    });
    exec.start_thread(1);
    assert!(exec.run_one_step());

    exec.stop_thread(1);
    assert_eq!(
        exec.recv_mesg(99, queue, false),
        RecvMesgOutcome::Delivered(0x1111)
    );
    assert_eq!(
        exec.recv_mesg(99, queue, false),
        RecvMesgOutcome::WouldBlock
    );
    assert_eq!(exec.peek_next_thread(), None);
    assert!(!exec.is_thread_dead(1));
}

#[test]
fn control_evidence_canonicalizes_hash_owned_insertion_order() {
    fn build(reversed: bool) -> Executor {
        let mut exec = Executor::new();
        let thread_ids = if reversed { [9, 3] } else { [3, 9] };
        for id in thread_ids {
            exec.create_thread(id, id as Priority, |_yielder, _resume| {});
        }

        let queue_offsets = if reversed {
            [0x2200, 0x1100]
        } else {
            [0x1100, 0x2200]
        };
        for offset in queue_offsets {
            let queue = RdramAddr::from_offset(offset);
            exec.create_mesg_queue(queue, 3);
            exec.inject_event(ExternalEvent::DirectPost {
                queue_addr: queue,
                msg: offset,
            });
        }

        let events = if reversed {
            [(8, 0x2200, 0x88), (2, 0x1100, 0x22)]
        } else {
            [(2, 0x1100, 0x22), (8, 0x2200, 0x88)]
        };
        for (event, queue, msg) in events {
            exec.set_event_mesg(event, RdramAddr::from_offset(queue), msg);
        }
        exec
    }

    let snapshot = build(false).control_evidence_snapshot();
    assert_eq!(snapshot, build(true).control_evidence_snapshot());
    assert_eq!(
        snapshot
            .threads
            .iter()
            .map(|thread| thread.id)
            .collect::<Vec<_>>(),
        vec![3, 9]
    );
    assert_eq!(
        snapshot
            .queues
            .iter()
            .map(|queue| queue.address.offset())
            .collect::<Vec<_>>(),
        vec![0x1100, 0x2200]
    );
    assert_eq!(
        snapshot
            .event_table
            .iter()
            .map(|registration| registration.event)
            .collect::<Vec<_>>(),
        vec![2, 8]
    );
}

#[test]
fn control_evidence_preserves_exact_equal_priority_run_order() {
    fn build(order: [ThreadId; 2]) -> ExecutorControlEvidenceSnapshot {
        let mut exec = Executor::new();
        exec.create_thread(1, 10, |_yielder, _resume| {});
        exec.create_thread(2, 10, |_yielder, _resume| {});
        exec.start_thread(order[0]);
        exec.start_thread(order[1]);
        exec.control_evidence_snapshot()
    }

    let first = build([1, 2]);
    let reversed = build([2, 1]);
    assert_eq!(first.threads, reversed.threads);
    assert_eq!(first.pending_resumes, reversed.pending_resumes);
    assert_eq!(
        first
            .pending_resumes
            .iter()
            .map(|pending| pending.thread)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_ne!(first.run_queue, reversed.run_queue);
}

#[test]
fn control_evidence_is_pointer_independent_and_nonmutating() {
    let mut first_rdram = vec![0u8; 0x4000];
    let mut second_rdram = vec![0u8; 0x4000];
    assert_ne!(first_rdram.as_mut_ptr(), second_rdram.as_mut_ptr());

    let mut first = Executor::new();
    let mut second = Executor::new();
    unsafe {
        first.set_rdram_base_with_len(first_rdram.as_mut_ptr(), first_rdram.len());
        second.set_rdram_base_with_len(second_rdram.as_mut_ptr(), second_rdram.len());
    }
    first.create_thread(4, 7, |_yielder, _resume| {});
    second.create_thread(4, 7, |_yielder, _resume| {});

    let snapshot = first.control_evidence_snapshot();
    assert_eq!(snapshot, second.control_evidence_snapshot());
    assert_eq!(first.control_evidence_snapshot(), snapshot);
    assert_eq!(first.peek_next_thread(), None);
}

#[test]
fn control_evidence_detects_each_owner_family_perturbation() {
    let baseline = Executor::new().control_evidence_snapshot();

    let mut rdram_bytes = vec![0u8; 32];
    let mut rdram = Executor::new();
    unsafe { rdram.set_rdram_base_with_len(rdram_bytes.as_mut_ptr(), rdram_bytes.len()) };
    assert_ne!(baseline.rdram, rdram.control_evidence_snapshot().rdram);

    let mut thread = Executor::new();
    thread.create_thread(1, 3, |_yielder, _resume| {});
    assert_ne!(baseline.threads, thread.control_evidence_snapshot().threads);

    let mut queue = Executor::new();
    queue.create_mesg_queue(RdramAddr::from_offset(0x100), 2);
    assert_ne!(baseline.queues, queue.control_evidence_snapshot().queues);

    let mut timer = Executor::new();
    timer.set_timer(7, 0, RdramAddr::from_offset(0x100), 5, 1);
    assert_ne!(baseline.timers, timer.control_evidence_snapshot().timers);

    let mut event = Executor::new();
    event.set_event_mesg(7, RdramAddr::from_offset(0x100), 5);
    assert_ne!(
        baseline.event_table,
        event.control_evidence_snapshot().event_table
    );

    let mut clock = Executor::new();
    clock.write_cp0_compare(1);
    clock.advance_time(3);
    let clock = clock.control_evidence_snapshot();
    assert_ne!(baseline.sim_time, clock.sim_time);
    assert_ne!(baseline.cp0_count, clock.cp0_count);
    assert_ne!(baseline.cp0_count_phase, clock.cp0_count_phase);
    assert_ne!(baseline.cp0_compare, clock.cp0_compare);
    assert_ne!(baseline.cp0_timer_pending, clock.cp0_timer_pending);

    let mut active = Executor::new();
    active.create_thread(1, 1, |yielder, _resume| {
        yielder.suspend(Yield::PauseSelf);
    });
    active.start_thread(1);
    assert!(active.run_one_step());
    active.run_queue.clear();
    active
        .threads
        .get_mut(&1)
        .expect("thread exists")
        .set_state(ThreadState::Running);
    active.running = Some(1);
    assert_eq!(
        active.control_evidence_snapshot().running,
        ExecutorRunningEvidenceSnapshot::Active(1)
    );

    let mut pending = Executor::new();
    pending.create_thread(1, 1, |yielder, _resume| {
        yielder.suspend(Yield::PauseSelf);
    });
    pending.start_thread(1);
    assert!(pending.run_one_step());
    let without_pending = pending.control_evidence_snapshot();
    pending.pending_resume.insert(1, Resume::WouldBlock);
    let with_pending = pending.control_evidence_snapshot();
    assert_eq!(without_pending.threads, with_pending.threads);
    assert_eq!(without_pending.run_queue, with_pending.run_queue);
    assert_ne!(
        without_pending.pending_resumes,
        with_pending.pending_resumes
    );
}

#[test]
fn control_evidence_rejects_corrupt_cross_owner_relationships() {
    let mut pending_time = Executor::new();
    pending_time.pending_time_target = Some(crate::EmulatedInstant::new(17));
    assert_eq!(
        pending_time.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::UncommittedTimeTarget(
            crate::EmulatedInstant::new(17)
        ))
    );

    let mut duplicate = Executor::new();
    duplicate.create_thread(1, 1, |_yielder, _resume| {});
    duplicate.start_thread(1);
    duplicate.run_queue.push(1);
    assert_eq!(
        duplicate.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::DuplicateRunQueueThread(1))
    );

    let mut wrong_waiter_state = Executor::new();
    let queue = RdramAddr::from_offset(0x100);
    wrong_waiter_state.create_mesg_queue(queue, 1);
    wrong_waiter_state.create_thread(2, 1, |_yielder, _resume| {});
    wrong_waiter_state.queue_mut(queue).block_receiver(2, 1);
    assert_eq!(
        wrong_waiter_state.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::ReceiverWaiterStateMismatch(
            2,
            ThreadState::Stopped
        ))
    );

    let mut stale_resume = Executor::new();
    stale_resume.create_thread(3, 1, |_yielder, _resume| {});
    stale_resume.pending_resume.insert(3, Resume::Continue);
    assert_eq!(
        stale_resume.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::PendingResumeThreadNotRunnable(3, ThreadState::Stopped))
    );
}

#[test]
fn stop_start_waiting_receiver_completes_from_queued_message() {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x100);
    exec.create_mesg_queue(queue, 1);
    exec.create_thread(1, 10, move |yielder, _| {
        assert_eq!(
            yielder.suspend(Yield::BlockOnRecv {
                mq_addr: queue,
                may_block: true
            }),
            Resume::Delivered(0x1234)
        );
    });
    exec.start_thread(1);
    assert!(exec.run_one_step());
    exec.stop_thread(1);
    exec.stop_thread(1);
    assert_eq!(exec.queue_activity(queue).unwrap().blocked_receivers, 0);
    exec.inject_event(ExternalEvent::DirectPost {
        queue_addr: queue,
        msg: 0x1234,
    });
    assert!(!exec.run_one_step());
    exec.create_thread(2, 1, move |yielder, _| {
        assert_eq!(
            yielder.suspend(Yield::BlockOnSend {
                mq_addr: queue,
                msg: 0x5678,
                may_block: true,
                jam: false
            }),
            Resume::SendUnblocked
        );
    });
    exec.start_thread(2);
    assert!(exec.run_one_step());
    assert_eq!(exec.queue_activity(queue).unwrap().blocked_senders, 1);
    exec.start_thread(1);
    assert_eq!(exec.validate_control_evidence_invariants(), Ok(()));
    assert!(exec.run_one_step());
    assert!(exec.run_one_step());
    assert_eq!(
        exec.recv_mesg(0, queue, false),
        RecvMesgOutcome::Delivered(0x5678)
    );
}

#[test]
fn stop_start_waiting_receiver_rejoins_its_priority_group() {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x100);
    exec.create_mesg_queue(queue, 1);
    for (id, priority, message) in [(1, 10, 0x22), (2, 10, 0x11), (3, 1, 0x33)] {
        exec.create_thread(id, priority, move |yielder, _| {
            assert_eq!(
                yielder.suspend(Yield::BlockOnRecv {
                    mq_addr: queue,
                    may_block: true
                }),
                Resume::Delivered(message)
            );
        });
        exec.start_thread(id);
        assert!(exec.run_one_step());
    }
    exec.stop_thread(1);
    exec.start_thread(1);
    assert_eq!(exec.validate_control_evidence_invariants(), Ok(()));
    assert!(!exec.run_one_step());
    for msg in [0x11, 0x22, 0x33] {
        exec.inject_event(ExternalEvent::DirectPost {
            queue_addr: queue,
            msg,
        });
        assert!(exec.run_one_step());
    }
    assert!(!exec.run_one_step());
}

#[test]
fn stop_start_waiting_sender_preserves_jam_and_waits_again_when_full() {
    for free_slot in [false, true] {
        let mut exec = Executor::new();
        let queue = RdramAddr::from_offset(0x100);
        exec.create_mesg_queue(queue, 2);
        for msg in [0x11, 0x22] {
            exec.inject_event(ExternalEvent::DirectPost {
                queue_addr: queue,
                msg,
            });
        }
        exec.create_thread(1, 10, move |yielder, _| {
            assert_eq!(
                yielder.suspend(Yield::BlockOnSend {
                    mq_addr: queue,
                    msg: 0x33,
                    may_block: true,
                    jam: true
                }),
                Resume::SendUnblocked
            );
        });
        exec.start_thread(1);
        assert!(exec.run_one_step());
        exec.stop_thread(1);
        assert_eq!(exec.queue_activity(queue).unwrap().blocked_senders, 0);
        if free_slot {
            assert_eq!(
                exec.recv_mesg(0, queue, false),
                RecvMesgOutcome::Delivered(0x11)
            );
        }
        exec.start_thread(1);
        assert_eq!(exec.validate_control_evidence_invariants(), Ok(()));
        if !free_slot {
            assert!(!exec.run_one_step());
            assert_eq!(
                exec.recv_mesg(0, queue, false),
                RecvMesgOutcome::Delivered(0x11)
            );
        }
        assert!(exec.run_one_step());
        assert_eq!(
            exec.recv_mesg(0, queue, false),
            RecvMesgOutcome::Delivered(0x33)
        );
        assert_eq!(
            exec.recv_mesg(0, queue, false),
            RecvMesgOutcome::Delivered(0x22)
        );
    }
}

#[test]
fn stop_start_waiting_sender_can_hand_off_to_a_new_receiver_or_be_destroyed() {
    for destroy in [false, true] {
        let mut exec = Executor::new();
        let queue = RdramAddr::from_offset(0x100);
        exec.create_mesg_queue(queue, 1);
        exec.inject_event(ExternalEvent::DirectPost {
            queue_addr: queue,
            msg: 0x11,
        });
        exec.create_thread(1, 10, move |yielder, _| {
            assert_eq!(
                yielder.suspend(Yield::BlockOnSend {
                    mq_addr: queue,
                    msg: 0x22,
                    may_block: true,
                    jam: false
                }),
                Resume::SendUnblocked
            );
        });
        exec.start_thread(1);
        assert!(exec.run_one_step());
        exec.stop_thread(1);
        assert_eq!(
            exec.recv_mesg(0, queue, false),
            RecvMesgOutcome::Delivered(0x11)
        );
        exec.create_thread(2, 5, move |yielder, _| {
            assert_eq!(
                yielder.suspend(Yield::BlockOnRecv {
                    mq_addr: queue,
                    may_block: true
                }),
                Resume::Delivered(0x22)
            );
        });
        exec.start_thread(2);
        assert!(exec.run_one_step());
        if destroy {
            exec.destroy_thread(1);
            assert!(!exec.stopped_waits.contains_key(&1));
            assert!(!exec.run_one_step());
        } else {
            exec.start_thread(1);
            assert!(exec.run_one_step());
            assert!(exec.run_one_step());
            assert_eq!(exec.queue_valid_count(queue), Some(0));
        }
        assert_eq!(exec.validate_control_evidence_invariants(), Ok(()));
    }
}

#[test]
fn stopping_a_woken_thread_preserves_its_delivered_queue_resume() {
    let observed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed_by_thread = observed.clone();
    let queue = RdramAddr::from_offset(0x100);
    let mut exec = Executor::new();
    exec.create_mesg_queue(queue, 1);
    exec.create_thread(1, 1, move |yielder, first| {
        observed_by_thread.borrow_mut().push(first);
        let resumed = yielder.suspend(Yield::BlockOnRecv {
            mq_addr: queue,
            may_block: true,
        });
        observed_by_thread.borrow_mut().push(resumed);
    });
    exec.start_thread(1);
    assert!(exec.run_one_step());
    exec.inject_event(ExternalEvent::DirectPost {
        queue_addr: queue,
        msg: 0xCAFE,
    });

    exec.stop_thread(1);
    let stopped_snapshot = exec.control_evidence_snapshot();
    assert!(stopped_snapshot.pending_resumes.is_empty());
    assert_eq!(
        stopped_snapshot.stopped_waits,
        vec![StoppedWaitEvidenceSnapshot {
            thread: 1,
            wait: StoppedWaitKindEvidenceSnapshot::CompletedResume(Resume::Delivered(0xCAFE)),
        }]
    );

    exec.start_thread(1);
    assert!(exec.run_one_step());
    assert_eq!(
        &*observed.borrow(),
        &[Resume::Start, Resume::Delivered(0xCAFE)]
    );
}

#[test]
fn opaque_native_continuations_are_intentionally_evidence_equal() {
    let mut yields_again = Executor::new();
    yields_again.create_thread(1, 1, |yielder, _resume| {
        yielder.suspend(Yield::PauseSelf);
        yielder.suspend(Yield::PauseSelf);
    });
    yields_again.start_thread(1);
    assert!(yields_again.run_one_step());

    let mut returns_next = Executor::new();
    returns_next.create_thread(1, 1, |yielder, _resume| {
        yielder.suspend(Yield::PauseSelf);
    });
    returns_next.start_thread(1);
    assert!(returns_next.run_one_step());

    assert_eq!(
        yields_again.control_evidence_snapshot(),
        returns_next.control_evidence_snapshot(),
        "native continuation differences are outside this evidence projection"
    );

    assert!(yields_again.run_one_step());
    assert!(returns_next.run_one_step());
    assert_ne!(
        yields_again.control_evidence_snapshot(),
        returns_next.control_evidence_snapshot(),
        "the next scheduling step exposes the intentionally opaque difference"
    );
}

#[test]
fn process_exit_rejects_an_active_run_token_owner() {
    let mut exec = Executor::new();
    exec.running = Some(77);
    let panic =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| exec.prepare_process_exit()));
    assert!(panic.is_err());
    exec.running = None;
}

#[test]
fn process_exit_does_not_double_panic_during_unwind_with_active_run_token() {
    struct ExitGuard(Executor);
    impl Drop for ExitGuard {
        fn drop(&mut self) {
            let summary = self.0.prepare_process_exit();
            assert_eq!(summary.threads, 1);
        }
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut exec = Executor::new();
        exec.create_thread(77, 10, |_, _| {});
        exec.running = Some(77);
        let _guard = ExitGuard(exec);
        panic!("simulated guest fault unwind");
    }));
    assert!(result.is_err(), "outer unwind completes without aborting");
}

#[test]
fn process_exit_succeeds_after_host_fault_even_if_run_token_was_set() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |_, _| {});
    exec.mark_host_fault();
    exec.running = Some(1);
    assert_eq!(exec.guest_crash(), GuestCrashState::HostFault);
    assert_eq!(exec.peek_next_thread(), None);
    let summary = exec.prepare_process_exit();
    assert_eq!(summary.threads, 1);
    assert_eq!(exec.running, None);
}

fn saved_mask(bits: u8) -> SavedRcpInterruptMask {
    SavedRcpInterruptMask::from_bits(bits).expect("test mask must be six bits")
}

#[test]
fn a_checkpoint_charges_retired_instructions_plus_device_stalls() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |yielder, _| {
        let _ = yielder.suspend(Yield::InstructionCheckpoint {
            instructions: 3,
            stall_cycles: 194,
            preemption: CheckpointPreemption::Interruptible,
        });
        let _ = yielder.suspend(Yield::InstructionCheckpoint {
            instructions: 0,
            stall_cycles: 6,
            preemption: CheckpointPreemption::Interruptible,
        });
    });
    exec.start_thread(1);

    assert!(exec.run_one_step());
    let first = exec.take_pending_time_target().expect("first checkpoint target");
    assert_eq!(first.get(), 197);
    exec.advance_clock_to(first.get());
    assert!(exec.run_one_step());
    let second = exec.take_pending_time_target().expect("stall-only checkpoint target");
    assert_eq!(second.get(), 203);
}

#[test]
fn same_thread_checkpoint_resume_is_not_a_logical_switch() {
    let mut exec = Executor::new();
    exec.create_thread_with_saved_rcp_interrupt_mask(1, 10, saved_mask(0x12), |yielder, _| {
        let _ = yielder.suspend(Yield::InstructionCheckpoint {
            instructions: 3,
            stall_cycles: 0,
            preemption: CheckpointPreemption::Interruptible,
        });
    });
    exec.start_thread(1);

    let mut switches = Vec::new();
    assert!(exec.run_one_step_with_thread_switch(|switch| switches.push(switch)));
    let target = exec
        .take_pending_time_target()
        .expect("checkpoint did not publish its time target");
    exec.advance_clock_to(target.get());
    assert!(exec.run_one_step_with_thread_switch(|switch| switches.push(switch)));

    assert_eq!(
        switches,
        vec![LogicalThreadSwitch {
            from: None,
            to: 1,
            saved_rcp_interrupt_mask: saved_mask(0x12),
        }]
    );
}

#[test]
fn logical_switches_report_a_then_b_then_a_with_each_saved_mask() {
    let mut exec = Executor::new();
    exec.create_thread_with_saved_rcp_interrupt_mask(1, 10, saved_mask(0x11), |yielder, _| {
        let _ = yielder.suspend(Yield::StopSelf);
    });
    exec.create_thread_with_saved_rcp_interrupt_mask(2, 5, saved_mask(0x22), |yielder, _| {
        let _ = yielder.suspend(Yield::PauseSelf);
    });
    exec.start_thread(1);
    exec.start_thread(2);

    let mut switches = Vec::new();
    assert!(exec.run_one_step_with_thread_switch(|switch| switches.push(switch)));
    assert!(exec.run_one_step_with_thread_switch(|switch| switches.push(switch)));
    exec.start_thread(1);
    assert!(exec.run_one_step_with_thread_switch(|switch| switches.push(switch)));

    assert_eq!(
        switches,
        vec![
            LogicalThreadSwitch {
                from: None,
                to: 1,
                saved_rcp_interrupt_mask: saved_mask(0x11),
            },
            LogicalThreadSwitch {
                from: Some(1),
                to: 2,
                saved_rcp_interrupt_mask: saved_mask(0x22),
            },
            LogicalThreadSwitch {
                from: Some(2),
                to: 1,
                saved_rcp_interrupt_mask: saved_mask(0x11),
            },
        ]
    );
}

#[test]
fn created_unstarted_thread_evidence_contains_its_explicit_saved_mask() {
    let mut exec = Executor::new();
    exec.create_thread_with_saved_rcp_interrupt_mask(7, 3, saved_mask(0x2a), |_, _| {});

    assert_eq!(
        exec.control_evidence_snapshot().threads,
        vec![ThreadEvidenceSnapshot {
            id: 7,
            priority: 3,
            state: ThreadState::Stopped,
            started: false,
            rcp_interrupt_mask: ThreadRcpInterruptMaskEvidenceSnapshot::Live(saved_mask(0x2a)),
        }]
    );
}

#[test]
fn running_thread_mask_api_returns_prior_and_current_typed_values() {
    let mut exec = Executor::new();
    exec.create_thread_with_saved_rcp_interrupt_mask(7, 3, saved_mask(0x2a), |_, _| {});
    exec.running = Some(7);

    assert_eq!(
        exec.running_thread_saved_rcp_interrupt_mask(),
        Some(saved_mask(0x2a))
    );
    assert_eq!(
        exec.replace_running_thread_saved_rcp_interrupt_mask(saved_mask(0x14)),
        saved_mask(0x2a)
    );
    assert_eq!(
        exec.running_thread_saved_rcp_interrupt_mask(),
        Some(saved_mask(0x14))
    );
    exec.running = None;
}

#[test]
fn external_destroy_retires_mask_and_resets_switch_identity() {
    let mut exec = Executor::new();
    exec.create_thread_with_saved_rcp_interrupt_mask(1, 10, saved_mask(0x15), |yielder, _| {
        let _ = yielder.suspend(Yield::PauseSelf);
    });
    exec.start_thread(1);
    assert!(exec.run_one_step_with_thread_switch(|_| {}));

    exec.destroy_thread(1);
    let destroyed = exec.control_evidence_snapshot();
    assert_eq!(destroyed.threads[0].state, ThreadState::Dead);
    assert_eq!(
        destroyed.threads[0].rcp_interrupt_mask,
        ThreadRcpInterruptMaskEvidenceSnapshot::Retired
    );
    assert_eq!(exec.last_resumed_thread, None);

    exec.create_thread_with_saved_rcp_interrupt_mask(2, 5, saved_mask(0x09), |_, _| {});
    exec.start_thread(2);
    let mut switch = None;
    assert!(exec.run_one_step_with_thread_switch(|observed| switch = Some(observed)));
    assert_eq!(
        switch,
        Some(LogicalThreadSwitch {
            from: None,
            to: 2,
            saved_rcp_interrupt_mask: saved_mask(0x09),
        })
    );
}

fn direct_pif_si_occurrence(at: u64, event_sequence: u64) -> crate::InterruptOccurrence {
    crate::InterruptOccurrence {
        source: crate::InterruptSource::Si,
        at: crate::EmulatedInstant::new(at),
        event_sequence,
    }
}

fn host_work_yield(occurrence: crate::InterruptOccurrence) -> Yield {
    Yield::HostInterruptAccepted {
        occurrence,
        profile: HostKernelAdapterProfile::N64RecompLibultraV1,
        service_class: HostKernelServiceClass::DirectPifSi,
    }
}

#[test]
fn host_interrupt_yield_binds_thread_acceptance_deadline_and_full_evidence() {
    let occurrence = direct_pif_si_occurrence(0, 41);
    let mut exec = Executor::new();
    exec.create_thread(7, 10, move |yielder, _| {
        let _ = yielder.suspend(host_work_yield(occurrence));
    });
    exec.start_thread(7);
    exec.advance_clock_to(160);
    assert!(exec.run_one_step());

    let expected = HostKernelWorkEvidenceSnapshot {
        profile: HostKernelAdapterProfile::N64RecompLibultraV1,
        service_class: HostKernelServiceClass::DirectPifSi,
        occurrence,
        interrupted_thread: 7,
        accepted_at: crate::EmulatedInstant::new(160),
        deadline: crate::EmulatedInstant::new(696),
    };
    assert_eq!(exec.host_kernel_work_deadline(), Some(expected.deadline));
    assert_eq!(
        exec.control_evidence_snapshot().host_kernel_work,
        Some(expected)
    );
    assert_eq!(
        HostKernelAdapterProfile::N64RecompLibultraV1
            .service_cycles(HostKernelServiceClass::DirectPifSi),
        Cycles::new(536)
    );
}

#[test]
fn active_host_work_blocks_every_guest_resume_until_ack_then_commit() {
    let occurrence = direct_pif_si_occurrence(0, 42);
    let mut exec = Executor::new();
    exec.create_thread(7, 10, move |yielder, _| {
        assert_eq!(
            yielder.suspend(host_work_yield(occurrence)),
            Resume::Continue
        );
    });
    exec.start_thread(7);
    exec.advance_clock_to(160);
    assert!(exec.run_one_step());

    let before_due = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| exec.run_one_step()));
    assert!(before_due.is_err());
    exec.advance_clock_to(695);
    assert!(exec.prepare_due_host_kernel_work().is_none());
    exec.advance_clock_to(696);
    let prepared = exec
        .prepare_due_host_kernel_work()
        .expect("work must prepare at its exact deadline");

    // The device acknowledgement belongs between prepare and commit.
    let before_commit =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| exec.run_one_step()));
    assert!(before_commit.is_err());
    let expected = prepared.evidence();
    let receipt = exec.commit_host_kernel_work(prepared);
    assert_eq!(receipt.evidence(), expected);
    assert_eq!(exec.host_kernel_work_deadline(), None);
    assert!(exec.run_one_step());
}

#[test]
fn due_tokens_cannot_service_a_replayed_occurrence() {
    let occurrence = direct_pif_si_occurrence(0, 43);
    let mut exec = Executor::new();
    exec.create_thread(7, 10, move |yielder, _| {
        let _ = yielder.suspend(host_work_yield(occurrence));
    });
    exec.start_thread(7);
    exec.advance_clock_to(160);
    assert!(exec.run_one_step());
    exec.advance_clock_to(696);
    let first = exec.prepare_due_host_kernel_work().unwrap();
    let replay = exec.prepare_due_host_kernel_work().unwrap();
    exec.commit_host_kernel_work(first);

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        exec.commit_host_kernel_work(replay)
    }));
    assert!(panic.is_err());
}

#[test]
fn host_work_is_single_slot_host_authority_only() {
    let occurrence = direct_pif_si_occurrence(0, 44);
    let mut exec = Executor::new();
    exec.create_thread(7, 10, |_, _| {});
    exec.accept_host_kernel_work(
        HostKernelAdapterProfile::N64RecompLibultraV1,
        HostKernelServiceClass::DirectPifSi,
        occurrence,
        7,
    );
    let overlap = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        exec.accept_host_kernel_work(
            HostKernelAdapterProfile::N64RecompLibultraV1,
            HostKernelServiceClass::DirectPifSi,
            direct_pif_si_occurrence(0, 45),
            7,
        )
    }));
    assert!(overlap.is_err());

    let mut guest = Executor::new_with_kernel_authority(KernelAuthority::guest_kernel());
    guest.create_thread(7, 10, |_, _| {});
    let wrong_authority = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        guest.accept_host_kernel_work(
            HostKernelAdapterProfile::N64RecompLibultraV1,
            HostKernelServiceClass::DirectPifSi,
            occurrence,
            7,
        )
    }));
    assert!(wrong_authority.is_err());
}

#[test]
fn process_reset_and_exit_clear_active_host_work() {
    let occurrence = direct_pif_si_occurrence(0, 46);
    let mut reset = Executor::new();
    reset.create_thread(7, 10, |_, _| {});
    let accepted = reset.accept_host_kernel_work(
        HostKernelAdapterProfile::N64RecompLibultraV1,
        HostKernelServiceClass::DirectPifSi,
        occurrence,
        7,
    );
    assert_eq!(
        reset.clear_host_kernel_work_for_process_reset(),
        Some(accepted)
    );
    assert_eq!(reset.host_kernel_work_deadline(), None);

    let mut exit = Executor::new();
    exit.create_thread(7, 10, |_, _| {});
    exit.accept_host_kernel_work(
        HostKernelAdapterProfile::N64RecompLibultraV1,
        HostKernelServiceClass::DirectPifSi,
        occurrence,
        7,
    );
    exit.prepare_process_exit();
    assert!(exit.host_kernel_work.is_none());
}

#[test]
fn teardown_and_reset_reclaims_suspended_stacks_and_restores_fresh_executor_state() {
    use std::cell::Cell;
    use std::rc::Rc;

    struct DropProbe(Rc<Cell<bool>>);
    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let never_started_dropped = Rc::new(Cell::new(false));
    let completed_dropped = Rc::new(Cell::new(false));
    let suspended_dropped = Rc::new(Cell::new(false));

    let mut exec = Executor::new();
    let q_addr = RdramAddr::from_offset(0x1000);
    exec.create_mesg_queue(q_addr, 4);
    exec.set_event_mesg(OS_EVENT_VI, q_addr, 0xBEEF);
    exec.set_timer(100, 0, q_addr, 0xCAFE, 1);
    exec.set_controller_port_state(0, crate::PortState::StandardControllerRumblePak);
    exec.set_controller_input(
        0,
        crate::ContInput {
            button: 0x8000,
            stick_x: 42,
            stick_y: -17,
        },
    );
    exec.advance_clock_to(500);
    exec.set_os_time(crate::OsTime::new(1234));

    let p1 = DropProbe(never_started_dropped.clone());
    exec.create_thread(1, 10, move |_yielder, _| {
        let _probe = p1;
    });

    let p2 = DropProbe(completed_dropped.clone());
    exec.create_thread(2, 20, move |_yielder, _| {
        let _probe = p2;
    });
    exec.start_thread(2);

    let p3 = DropProbe(suspended_dropped.clone());
    exec.create_thread(3, 15, move |yielder, _| {
        let _probe = p3;
        let _ = yielder.suspend(Yield::BlockOnRecv {
            mq_addr: q_addr,
            may_block: true,
        });
    });
    exec.start_thread(3);

    assert!(exec.run_one_step()); // thread 2 runs to completion
    assert!(exec.run_one_step()); // thread 3 blocks on q_addr
    assert_eq!(exec.peek_next_priority(), None);
    assert!(completed_dropped.get());
    assert!(!never_started_dropped.get());
    assert!(!suspended_dropped.get());

    // SAFETY: no external pointer references any coroutine stack and no
    // stack-local Drop is required for memory safety.
    let summary = unsafe { exec.teardown_and_reset() };
    assert_eq!(
        summary,
        SessionTeardownSummary {
            threads: 3,
            reclaimed_coroutines: 1,
        }
    );
    assert!(
        never_started_dropped.get(),
        "never-started coroutine closure must still drop normally"
    );
    assert!(
        !suspended_dropped.get(),
        "session teardown must reclaim suspended stack without unwinding across foreign frames"
    );

    let fresh = Executor::new();
    assert_eq!(
        exec.control_evidence_snapshot(),
        fresh.control_evidence_snapshot(),
        "teardown_and_reset must produce a control snapshot identical to Executor::new()"
    );
    assert_eq!(
        exec.peripherals_evidence_snapshot(),
        fresh.peripherals_evidence_snapshot(),
        "teardown_and_reset must reset all peripheral state to Executor::new()"
    );
    assert_eq!(exec.sim_time(), 0);
    assert_eq!(exec.resume_epoch(), 0);
    assert_eq!(exec.next_timer_deadline(), None);
    assert!(!exec.has_registered_threads());
    assert!(!exec.thread_exists(1));
    assert!(!exec.thread_exists(2));
    assert!(!exec.thread_exists(3));

    // A second session can immediately reuse the exact same thread IDs and queues.
    let ran_again = Rc::new(Cell::new(false));
    let ran_again_clone = ran_again.clone();
    exec.create_mesg_queue(q_addr, 2);
    exec.create_thread(3, 10, move |_yielder, _| {
        ran_again_clone.set(true);
    });
    exec.start_thread(3);
    assert!(exec.run_one_step());
    assert!(ran_again.get());
    assert_eq!(exec.resume_epoch(), 1);
}

#[test]
fn teardown_and_reset_panics_when_thread_is_running() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |_, _| {});
    exec.running = Some(1);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        exec.teardown_and_reset()
    }));
    assert!(result.is_err());
    exec.running = None;
}

#[test]
fn recreating_queue_with_blocked_waiters_orphans_them_cleanly() {
    use std::cell::Cell;
    use std::rc::Rc;

    let mut exec = Executor::new();
    let recv_q = RdramAddr::from_offset(0x400);
    let send_q = RdramAddr::from_offset(0x500);
    exec.create_mesg_queue(recv_q, 1);
    exec.create_mesg_queue(send_q, 1);

    let got = Rc::new(Cell::new(None));
    let got_clone = got.clone();
    exec.create_thread(1, 20, move |y, _| {
        let res = y.suspend(Yield::BlockOnRecv {
            mq_addr: recv_q,
            may_block: true,
        });
        let Resume::Delivered(msg) = res else {
            panic!("expected Delivered, got {res:?}");
        };
        got_clone.set(Some(msg));
    });
    exec.create_thread(2, 10, move |y, _| {
        let _ = y.suspend(Yield::BlockOnSend {
            mq_addr: send_q,
            msg: 0x11,
            may_block: true,
            jam: false,
        });
        let _ = y.suspend(Yield::BlockOnSend {
            mq_addr: send_q,
            msg: 0x42,
            may_block: true,
            jam: false,
        });
    });
    exec.start_thread(1);
    exec.start_thread(2);

    while exec.run_one_step() {}

    // Re-create both queues while threads 1 and 2 are parked on them.
    exec.create_mesg_queue(recv_q, 2);
    exec.create_mesg_queue(send_q, 2);

    let snap = exec.control_evidence_snapshot();
    assert_eq!(
        snap.orphaned_waits,
        vec![
            StoppedWaitEvidenceSnapshot {
                thread: 1,
                wait: StoppedWaitKindEvidenceSnapshot::Recv { queue_addr: recv_q },
            },
            StoppedWaitEvidenceSnapshot {
                thread: 2,
                wait: StoppedWaitKindEvidenceSnapshot::Send {
                    queue_addr: send_q,
                    msg: 0x42,
                    placement: SendPlacement::Tail,
                },
            },
        ]
    );

    // Sending to the recreated queue must NOT wake orphaned thread 1.
    exec.inject_event(ExternalEvent::DirectPost {
        queue_addr: recv_q,
        msg: 0x99,
    });
    assert!(!exec.run_one_step());
    assert_eq!(got.get(), None);

    // Direct osStartThread on an orphaned waiter is a no-op (matching libultra
    // osStartThread on an OS_STATE_WAITING thread): it must not panic or wake it.
    exec.start_thread(1);
    assert!(!exec.run_one_step());
    assert_eq!(got.get(), None);
    assert_eq!(exec.control_evidence_snapshot().orphaned_waits.len(), 2);

    // osStopThread + osStartThread detaches thread 1 from orphaned_waits and
    // re-evaluates its recv against the recreated queue, receiving 0x99.
    exec.stop_thread(1);
    assert_eq!(exec.control_evidence_snapshot().orphaned_waits.len(), 1);
    exec.start_thread(1);
    while exec.run_one_step() {}
    assert_eq!(got.get(), Some(0x99));

    // osDestroyThread clears thread 2 from orphaned_waits cleanly.
    exec.destroy_thread(2);
    assert!(exec.control_evidence_snapshot().orphaned_waits.is_empty());
}

#[test]
fn orphaned_wait_invariants_reject_corrupt_entries() {
    let q = RdramAddr::from_offset(0x400);

    let mut bad_resume = Executor::new();
    bad_resume.create_thread(1, 10, |_, _| {});
    bad_resume
        .threads
        .get_mut(&1)
        .unwrap()
        .set_state(ThreadState::BlockedOnRecv);
    bad_resume
        .orphaned_waits
        .insert(1, StoppedQueueWait::CompletedResume(Resume::WouldBlock));
    assert_eq!(
        bad_resume.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::OrphanedWaitCompletedResume(1))
    );

    let mut wrong_state = Executor::new();
    wrong_state.create_thread(1, 10, |_, _| {});
    wrong_state
        .orphaned_waits
        .insert(1, StoppedQueueWait::Recv(q));
    assert_eq!(
        wrong_state.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::ReceiverWaiterStateMismatch(
            1,
            ThreadState::Stopped,
        ))
    );

    let mut never_started = Executor::new();
    never_started.create_mesg_queue(q, 1);
    never_started.create_thread(1, 10, |_, _| {});
    never_started
        .threads
        .get_mut(&1)
        .unwrap()
        .set_state(ThreadState::BlockedOnRecv);
    never_started
        .orphaned_waits
        .insert(1, StoppedQueueWait::Recv(q));
    assert_eq!(
        never_started.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::OrphanedWaitNeverStarted(1))
    );

    let mut missing_queue = Executor::new();
    missing_queue.create_mesg_queue(q, 1);
    missing_queue.create_thread(1, 10, move |y, _| {
        let _ = y.suspend(Yield::BlockOnRecv {
            mq_addr: q,
            may_block: true,
        });
    });
    missing_queue.start_thread(1);
    while missing_queue.run_one_step() {}
    missing_queue.create_mesg_queue(q, 1);
    missing_queue.queues.remove(&q.offset());
    assert_eq!(
        missing_queue.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::OrphanedWaitUnknownQueue(1, q))
    );
}

#[test]
fn a_guest_crash_parks_the_thread_and_schedules_nothing_else() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |yielder, _| {
        let _ = yielder.suspend(Yield::GuestCrashed);
        unreachable!("a crashed coroutine is never resumed");
    });
    exec.create_thread(2, 5, |yielder, _| loop {
        let _ = yielder.suspend(Yield::PauseSelf);
    });
    exec.start_thread(1);
    exec.start_thread(2);

    assert_eq!(exec.guest_crash(), GuestCrashState::Running);
    assert!(exec.run_one_step(), "thread 1 runs and crashes");
    assert_eq!(exec.guest_crash(), GuestCrashState::Crashed { thread: 1 });
    assert_eq!(exec.peek_next_thread(), None);
    assert!(
        !exec.run_one_step(),
        "runnable thread 2 must not run after the crash"
    );
    exec.start_thread(1);
    assert!(!exec.run_one_step(), "restarting the crashed thread cannot resume it");

    let summary = exec.prepare_process_exit();
    assert_eq!(summary.threads, 2);
}

#[test]
fn a_crashed_executor_refuses_new_guest_threads() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |yielder, _| {
        let _ = yielder.suspend(Yield::GuestCrashed);
        unreachable!("a crashed coroutine is never resumed");
    });
    exec.start_thread(1);
    assert!(exec.run_one_step());

    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        exec.create_thread(2, 5, |_, _| {});
    }))
    .expect_err("creating a thread on a crashed executor must trap");
    let message = refused.downcast_ref::<String>().expect("formatted refusal");
    assert!(
        message.starts_with("cannot create guest thread 2: guest thread 1 crashed"),
        "{message}"
    );
    assert_eq!(exec.prepare_process_exit().threads, 1);
}

#[test]
fn compare_match_instant_is_the_first_instant_that_latches_ip7() {
    for (count, compare, odd_phase) in [
        (0u32, 5u32, false),
        (0, 5, true),
        (0xFFFF_FFFE, 1, true),
        (7, 7, false),
    ] {
        let setup = || {
            let mut exec = Executor::new();
            if odd_phase {
                exec.advance_time(1);
            }
            exec.set_cp0_count(count);
            exec.write_cp0_compare(compare);
            if odd_phase {
                exec.advance_time(2);
            }
            exec
        };
        let at = setup().cp0_compare_match_instant().get();
        let mut before = setup();
        before.advance_time(at - 1);
        assert!(
            !before.cp0_timer_pending(),
            "count {count:#x} compare {compare:#x} odd {odd_phase}: latched before {at}"
        );
        let mut reached = setup();
        reached.advance_time(at);
        assert!(
            reached.cp0_timer_pending(),
            "count {count:#x} compare {compare:#x} odd {odd_phase}: not latched at {at}"
        );
    }
}

/// A CP0 clock that moves one cycle at a time. The write lands behind `write_at`
/// cycles, and Count can match it from the next step on.
fn stepped_match(count: u32, phase: u8, compare: u32, write_at: u32, end: u32) -> bool {
    let (mut count, mut phase, mut pending) = (count, phase, false);
    for cycle in 1..=end {
        phase ^= 1;
        if phase == 0 {
            count = count.wrapping_add(1);
            pending |= cycle > write_at && count == compare;
        }
    }
    pending
}

#[test]
fn a_compare_write_matches_only_behind_its_place_in_the_checkpoint() {
    const END: u32 = 12;
    for base in [100u32, u32::MAX - 2] {
        for phase in [0u8, 1] {
            for write_at in 0..END {
                for ahead in -3i32..=8 {
                    let compare = base.wrapping_add_signed(ahead);
                    for deadline in 0..=END {
                        let mut exec = Executor::new();
                        exec.advance_time(u64::from(phase));
                        exec.restore_cp0_clock(base, 0, true);
                        exec.cp0_count_phase = phase;
                        let start = exec.sim_time();
                        exec.write_cp0_compare_within_checkpoint(compare, write_at);
                        assert!(!exec.cp0_timer_pending(), "the write acknowledges IP7");
                        let first = exec.cp0_compare_match_instant().get() - start;
                        let at = format!(
                            "Count {base:#x} phase {phase} Compare {ahead} written after {write_at}"
                        );
                        for now in [deadline, END] {
                            exec.advance_clock_to(start + u64::from(now));
                            let want = stepped_match(base, phase, compare, write_at, now);
                            assert_eq!(exec.cp0_timer_pending(), want, "{at}, at {now}");
                            assert_eq!(first <= u64::from(now), want, "{at}, first {first}");
                            // Nothing may resume or save in front of the write.
                            let open = now < write_at;
                            assert_eq!(exec.validate_control_evidence_invariants().is_err(), open);
                        }
                        let next = exec.cp0_compare_match_instant().get() - start;
                        let wrap = 1u64 << 33;
                        assert!(next == first || next == first + wrap, "{at}, next {next}");
                    }
                }
            }
        }
    }
}

fn spinning_executor(priority: Priority) -> Executor {
    let mut exec = Executor::new();
    exec.set_cp0_count(0);
    exec.write_cp0_compare(1_000);
    exec.create_thread(1, priority, |_, _| {});
    exec.start_thread(1);
    exec
}

#[test]
fn idle_spin_horizon_is_the_earliest_executor_event() {
    let mut exec = spinning_executor(10);
    assert_eq!(exec.idle_spin_horizon(1, true).map(crate::EmulatedInstant::get), Some(2_000));
    exec.set_timer(700, 0, RdramAddr::from_offset(0x100), 1, 1);
    assert_eq!(exec.idle_spin_horizon(1, true).map(crate::EmulatedInstant::get), Some(700));
}

#[test]
fn idle_spin_horizon_refuses_when_the_next_checkpoint_could_switch_threads() {
    let mut exec = spinning_executor(10);
    exec.create_thread(2, 5, |_, _| {});
    exec.start_thread(2);
    assert!(
        exec.idle_spin_horizon(1, true).is_some(),
        "a lower-priority runnable never runs while the spinner is runnable"
    );
    exec.create_thread(3, 10, |_, _| {});
    exec.start_thread(3);
    assert!(
        exec.idle_spin_horizon(1, true).is_some(),
        "a checkpoint never hands the CPU to an equal priority"
    );
    exec.create_thread(4, 11, |_, _| {});
    exec.start_thread(4);
    assert_eq!(
        exec.idle_spin_horizon(1, true),
        None,
        "a higher-priority runnable takes the CPU at the next checkpoint"
    );
}

#[test]
fn idle_spin_horizon_leaves_idle_drain_priorities_to_the_host_drain() {
    let exec = spinning_executor(crate::thread::OS_PRIORITY_IDLE);
    assert_eq!(exec.idle_spin_horizon(1, true), None);
    assert_eq!(
        exec.idle_spin_horizon(1, false).map(crate::EmulatedInstant::get),
        Some(2_000),
        "a host that never skips the thread leaves the batch to it"
    );
}

#[test]
fn idle_spin_horizon_refuses_under_the_compatibility_retrace_ticker() {
    let mut exec = spinning_executor(10);
    exec.arm_retrace(1_000);
    assert_eq!(exec.idle_spin_horizon(1, true), None);
}

fn checkpoint_then_stop(yielder: &corosensei::Yielder<Resume, Yield>, checkpoints: usize) {
    for _ in 0..checkpoints {
        let _ = yielder.suspend(Yield::InstructionCheckpoint {
            instructions: 3,
            stall_cycles: 0,
            preemption: CheckpointPreemption::Interruptible,
        });
    }
    let _ = yielder.suspend(Yield::StopSelf);
}

fn run_checkpoint(exec: &mut Executor) {
    assert!(exec.run_one_step());
    let target = exec
        .take_pending_time_target()
        .expect("checkpoint did not publish its time target");
    exec.advance_clock_to(target.get());
}

#[test]
fn checkpoint_keeps_the_cpu_over_an_equal_priority_peer() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |yielder, _| checkpoint_then_stop(yielder, 2));
    exec.create_thread(2, 10, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.start_thread(1);
    exec.start_thread(2);

    run_checkpoint(&mut exec);
    assert_eq!(exec.peek_next_thread(), Some(1), "libultra does not time-slice");
    run_checkpoint(&mut exec);
    assert_eq!(exec.peek_next_thread(), Some(1));
    assert!(exec.run_one_step());
    assert_eq!(exec.peek_next_thread(), Some(2), "the peer runs once the owner stops");
}

#[test]
fn a_thread_preempted_at_a_checkpoint_waits_behind_its_equal_priority_peers() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |yielder, _| checkpoint_then_stop(yielder, 1));
    exec.create_thread(2, 10, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.create_thread(3, 20, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.start_thread(1);
    exec.start_thread(2);

    run_checkpoint(&mut exec);
    assert_eq!(exec.peek_next_thread(), Some(1));
    exec.start_thread(3);
    assert_eq!(exec.peek_next_thread(), Some(3), "a higher priority preempts");
    assert!(exec.run_one_step());
    assert_eq!(
        exec.peek_next_thread(),
        Some(2),
        "libultra re-enqueues the preempted thread behind equal priorities"
    );
}

/// [`run_checkpoint`], committing the OS timers due by its target as the
/// ABI's deadline walk does.
fn run_timed_checkpoint(exec: &mut Executor) {
    assert!(exec.run_one_step());
    let target = exec
        .take_pending_time_target()
        .expect("checkpoint did not publish its time target");
    exec.advance_time(target.get());
}

fn checkpoint_with(yielder: &corosensei::Yielder<Resume, Yield>, preemption: CheckpointPreemption) {
    let _ = yielder.suspend(Yield::InstructionCheckpoint {
        instructions: 3,
        stall_cycles: 0,
        preemption,
    });
}

/// A timer message readies thread 3 while thread 1 checkpoints with Status
/// masking every interrupt, then checkpoints again with interrupts open.
fn masked_then_unmasked_with_a_waiter_readied(
    owner_priority: Priority,
) -> (Executor, ThreadId, ThreadId) {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x3000);
    exec.create_mesg_queue(queue, 1);
    exec.create_thread(1, owner_priority, |yielder, _| {
        checkpoint_with(yielder, CheckpointPreemption::Masked);
        checkpoint_with(yielder, CheckpointPreemption::Interruptible);
        let _ = yielder.suspend(Yield::StopSelf);
    });
    exec.create_thread(3, 20, move |yielder, _| {
        let _ = yielder.suspend(Yield::BlockOnRecv {
            mq_addr: queue,
            may_block: true,
        });
        let _ = yielder.suspend(Yield::StopSelf);
    });
    exec.start_thread(3);
    assert!(exec.run_one_step(), "the waiter parks on its queue");
    exec.start_thread(1);
    exec.set_timer(1, 0, queue, 7, 1);
    (exec, 1, 3)
}

#[test]
fn a_checkpoint_with_interrupts_masked_keeps_the_cpu_over_a_readied_higher_priority() {
    let (mut exec, owner, waiter) = masked_then_unmasked_with_a_waiter_readied(10);

    run_timed_checkpoint(&mut exec);
    assert_eq!(
        exec.peek_next_thread(),
        Some(owner),
        "no interrupt dispatches the waiter while Status masks it"
    );
    assert!(exec.control_evidence_snapshot().continuing_masked);
    run_checkpoint(&mut exec);
    assert_eq!(
        exec.peek_next_thread(),
        Some(waiter),
        "the waiter preempts at the first checkpoint with interrupts open"
    );
    assert!(!exec.control_evidence_snapshot().continuing_masked);
}

#[test]
fn a_switch_held_by_a_masked_checkpoint_is_visible_until_the_dispatch() {
    let (mut exec, owner, waiter) = masked_then_unmasked_with_a_waiter_readied(10);
    assert!(
        !exec.running_thread_outranked(),
        "nothing outranks the owner yet"
    );

    run_timed_checkpoint(&mut exec);
    assert_eq!(exec.peek_next_thread(), Some(owner));
    assert!(
        exec.running_thread_outranked(),
        "the readied waiter is held behind the masked owner"
    );
    run_checkpoint(&mut exec);
    assert_eq!(exec.peek_next_thread(), Some(waiter));
    assert!(exec.run_one_step(), "the waiter runs");
    assert!(
        !exec.running_thread_outranked(),
        "the waiter stopped and nothing holds the CPU"
    );
}

#[test]
fn a_masked_bootstrap_checkpoint_holds_no_switch() {
    let (mut exec, _, _) =
        masked_then_unmasked_with_a_waiter_readied(crate::BOOTSTRAP_THREAD_PRIORITY);

    run_timed_checkpoint(&mut exec);
    assert!(!exec.running_thread_outranked());
}

#[test]
fn a_masked_bootstrap_checkpoint_still_yields_to_the_threads_it_started() {
    let (mut exec, _, waiter) =
        masked_then_unmasked_with_a_waiter_readied(crate::BOOTSTRAP_THREAD_PRIORITY);

    run_timed_checkpoint(&mut exec);
    assert_eq!(exec.peek_next_thread(), Some(waiter));
}

#[test]
fn a_nonblocking_receive_keeps_the_cpu_over_an_equal_priority_peer() {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x3000);
    exec.create_mesg_queue(queue, 1);
    exec.create_thread(1, 10, move |yielder, _| {
        let _ = yielder.suspend(Yield::BlockOnRecv {
            mq_addr: queue,
            may_block: false,
        });
        let _ = yielder.suspend(Yield::StopSelf);
    });
    exec.create_thread(2, 10, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.start_thread(1);
    exec.start_thread(2);

    assert!(exec.run_one_step());
    assert_eq!(exec.peek_next_thread(), Some(1));
}

#[test]
fn a_nonblocking_send_keeps_the_cpu_over_an_equal_priority_peer() {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x3000);
    exec.create_mesg_queue(queue, 1);
    exec.create_thread(1, 10, move |yielder, _| {
        let _ = yielder.suspend(Yield::BlockOnSend {
            mq_addr: queue,
            msg: 7,
            may_block: false,
            jam: false,
        });
        let _ = yielder.suspend(Yield::StopSelf);
    });
    exec.create_thread(2, 10, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.start_thread(1);
    exec.start_thread(2);

    assert!(exec.run_one_step());
    assert_eq!(exec.peek_next_thread(), Some(1));
}

#[test]
fn a_restarted_waiter_joins_the_back_of_its_band() {
    let mut exec = Executor::new();
    let queue = RdramAddr::from_offset(0x3000);
    exec.create_mesg_queue(queue, 1);
    exec.create_thread(1, 10, |yielder, _| checkpoint_then_stop(yielder, 1));
    exec.create_thread(2, 10, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.create_thread(3, 10, move |yielder, _| {
        let _ = yielder.suspend(Yield::BlockOnRecv {
            mq_addr: queue,
            may_block: true,
        });
        let _ = yielder.suspend(Yield::StopSelf);
    });
    exec.start_thread(3);
    assert!(exec.run_one_step(), "3 blocks receiving");
    exec.stop_thread(3);
    exec.start_thread(1);
    exec.start_thread(2);

    run_checkpoint(&mut exec);
    exec.inject_event(ExternalEvent::DirectPost {
        queue_addr: queue,
        msg: 0xABCD,
    });
    exec.start_thread(3);
    assert_eq!(exec.peek_next_thread(), Some(1), "the checkpointed thread keeps the CPU");
    assert_eq!(exec.validate_control_evidence_invariants(), Ok(()));
    assert!(exec.run_one_step());
    assert_eq!(exec.peek_next_thread(), Some(2), "the restarted waiter queues behind 2");
}

#[test]
fn reprioritizing_a_peer_keeps_the_continuing_thread_first_in_its_band() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |yielder, _| checkpoint_then_stop(yielder, 1));
    exec.create_thread(2, 20, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.start_thread(1);

    run_checkpoint(&mut exec);
    exec.start_thread(2);
    exec.set_thread_pri(2, 10);
    assert_eq!(exec.peek_next_thread(), Some(1));
    assert_eq!(exec.validate_control_evidence_invariants(), Ok(()));
}

#[test]
fn destroying_the_continuing_thread_clears_its_claim() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |yielder, _| checkpoint_then_stop(yielder, 1));
    exec.create_thread(2, 10, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.start_thread(1);
    exec.start_thread(2);

    run_checkpoint(&mut exec);
    exec.destroy_thread(1);
    assert_eq!(exec.control_evidence_snapshot().continuing, None);
    assert_eq!(exec.validate_control_evidence_invariants(), Ok(()));
    assert_eq!(exec.peek_next_thread(), Some(2));
}

#[test]
fn control_evidence_rejects_a_continuing_thread_behind_an_equal_peer() {
    let mut exec = Executor::new();
    exec.create_thread(1, 10, |yielder, _| checkpoint_then_stop(yielder, 1));
    exec.create_thread(2, 10, |yielder, _| checkpoint_then_stop(yielder, 0));
    exec.start_thread(1);
    exec.start_thread(2);
    run_checkpoint(&mut exec);
    exec.run_queue.swap(0, 1);
    assert_eq!(
        exec.validate_control_evidence_invariants(),
        Err(ExecutorControlInvariantError::ContinuingThreadNotFirstInBand(1))
    );
}

/// A held checkpoint is inside an instruction: neither an open Status nor the
/// bootstrap priority lets another thread in. The thread asks once per
/// instruction and then gives way.
#[test]
fn a_held_checkpoint_keeps_the_cpu_until_the_thread_asks() {
    for (priority, masked_switch) in [(10, false), (crate::BOOTSTRAP_THREAD_PRIORITY, true)] {
        let mut exec = Executor::new();
        let queue = RdramAddr::from_offset(0x3000);
        exec.create_mesg_queue(queue, 1);
        exec.create_thread(1, priority, |yielder, _| {
            checkpoint_with(yielder, CheckpointPreemption::Held);
            checkpoint_with(yielder, CheckpointPreemption::Interruptible);
            let _ = yielder.suspend(Yield::StopSelf);
        });
        exec.create_thread(3, 20, move |yielder, _| {
            let _ = yielder.suspend(Yield::BlockOnRecv {
                mq_addr: queue,
                may_block: true,
            });
            let _ = yielder.suspend(Yield::StopSelf);
        });
        exec.start_thread(3);
        assert!(exec.run_one_step());
        exec.start_thread(1);
        exec.set_timer(1, 0, queue, 7, 1);

        run_timed_checkpoint(&mut exec);
        assert_eq!(
            exec.peek_next_thread(),
            Some(1),
            "held at priority {priority}"
        );
        exec.running = Some(1);
        assert!(exec.switch_due(true));
        assert_eq!(exec.switch_due(false), masked_switch);
        exec.running = None;
        run_checkpoint(&mut exec);
        assert_eq!(exec.peek_next_thread(), Some(3));
    }
}

#[test]
fn count_reset_preserves_a_timer_edge_through_its_completion() {
    for phase in [0, 1] {
        for reset in 1..=7 {
            for split in 0..=12 {
                let mut exec = Executor::new();
                exec.restore_cp0_clock(u32::MAX - 1, 0, false);
                exec.cp0_count_phase = phase;
                exec.set_cp0_count_within_checkpoint(u32::MAX - 2, reset);
                let first = if reset >= 4 - u32::from(phase) {
                    4 - u32::from(phase)
                } else {
                    reset + 6
                };
                assert_eq!(exec.cp0_compare_match_instant().get(), u64::from(first));
                for cut in [split, 14] {
                    exec.advance_clock_to(u64::from(cut));
                    assert_eq!(exec.cp0_timer_pending(), cut >= first);
                }
            }
        }
    }
}
