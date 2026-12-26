//! #1089/#982: a CPU that asks a whole-run RSP task to yield sees it finish soon
//! after, not at the end of a run that could not see the request.
use super::*;
use crate::state_codec::{StateCodec, StateReader};

type Fabric = DeviceFabric<InMemoryRom, TestTiming>;

const LONG: u64 = 5_000_000;
const REQUEST: u64 = 100_000;
const DELAY: u64 = 6_144;
const EARLY: u64 = REQUEST + DELAY;
const SET_SIG2: u32 = 1 << 14;
const SET_SIG3: u32 = 1 << 16;
const FINISH_EARLY: SpYieldResponse =
    SpYieldResponse::FinishEarly { delay_cycles: Cycles::new(DELAY) };

fn write(offset: u64, command: u32) -> SpSignalWrite {
    SpSignalWrite { offset: Cycles::new(offset), command }
}

fn start(plan: RcpTaskCompletionPlan, writes: &[SpSignalWrite], answer: SpYieldResponse) -> Fabric {
    let mut fabric = fabric();
    fabric.sp_status = 0;
    fabric.start_whole_run_rcp_task(plan, Cycles::new(LONG), writes, answer).unwrap();
    fabric
}

fn long_task(answer: SpYieldResponse) -> Fabric {
    start(RcpTaskCompletionPlan::SpOnly, &[], answer)
}

fn advance(fabric: &mut Fabric, to: u64) -> Vec<DeviceNotification> {
    fabric.advance_to(at(to), &mut Rdram::new(0x100)).unwrap()
}

/// The raw store the guest's kernel makes.
fn write_status(fabric: &mut Fabric, command: u32) {
    assert_eq!(fabric.write_mmio(SP_STATUS_REG, command).unwrap(), DeviceMmioWriteEffect::None);
}

fn request_at(fabric: &mut Fabric, when: u64) {
    advance(fabric, when);
    write_status(fabric, SP_SET_YIELD);
}

fn events(fabric: &Fabric) -> Vec<(u64, ScheduledDeviceEventKind)> {
    fabric.scheduled_events().map(|event| (event.at.get(), event.kind)).collect()
}

fn reload(saved: &mut Fabric) -> Fabric {
    let mut bytes = Vec::new();
    saved.save_state().encode(&mut bytes);
    let mut reader = StateReader::new(&bytes);
    let state = StateCodec::decode(&mut reader).unwrap();
    reader.finish().unwrap();
    let mut loaded = fabric();
    loaded.load_state(state);
    assert_eq!(loaded.evidence_snapshot(), saved.evidence_snapshot());
    loaded
}

const SP_DONE: DeviceNotification = DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Sp);
const DP_DONE: DeviceNotification = DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Dp);

#[test]
fn yield_request_brings_whole_run_completion_forward() {
    let mut fabric = long_task(FINISH_EARLY);
    request_at(&mut fabric, REQUEST);
    assert_eq!(fabric.sp_halt_wait(), SpHaltWait::CompletesAt(at(EARLY)));
    assert!(advance(&mut fabric, EARLY - 1).is_empty());
    assert_eq!(fabric.sp_status(), SP_STATUS_YIELD);
    assert!(!fabric.interrupt_pending(InterruptSource::Sp));

    assert_eq!(advance(&mut fabric, EARLY), [SP_DONE]);
    assert!(fabric.interrupt_pending(InterruptSource::Sp));
    // It finished: `osSpTaskYielded` reads YIELDED clear.
    assert_eq!(fabric.sp_status(), SP_STATUS_HALT | SP_STATUS_BROKE | SP_STATUS_YIELD);
    assert_eq!(fabric.evidence_snapshot().sp_yield_response, SpYieldResponse::RunsToCompletion);
    assert!(advance(&mut fabric, LONG + 1).is_empty(), "the old deadline must be gone");
}

#[test]
fn yield_request_keeps_signal_order() {
    // One is out before the request, one is due before the new end, and three are not.
    let writes = [
        write(50, SP_SET_YIELDED),
        write(REQUEST + 10, SP_CLR_YIELDED),
        write(LONG / 2, SET_SIG2),
        write(LONG / 2, SET_SIG3),
        write(LONG, 1 << 13),
    ];
    let mut fabric = start(RcpTaskCompletionPlan::SpOnly, &writes, FINISH_EARLY);
    request_at(&mut fabric, REQUEST);
    use ScheduledDeviceEventKind::{Sp, SpSignal};
    assert_eq!(
        events(&fabric),
        [
            (REQUEST + 10, SpSignal(SP_CLR_YIELDED)),
            (EARLY, SpSignal(SET_SIG2)),
            (EARLY, SpSignal(SET_SIG3)),
            (EARLY, SpSignal(1 << 13)),
            (EARLY, Sp),
        ]
    );
    assert_eq!(advance(&mut fabric, EARLY), [SP_DONE]);
    let signals = fabric.sp_status() & SP_STATUS_SIGNALS;
    assert_eq!(signals, SP_STATUS_YIELD | SP_STATUS_SIGNAL_0 << 3, "set and cleared in order");
}

#[test]
fn yield_request_leaves_dpc_retirement() {
    let mut fabric = long_task(FINISH_EARLY);
    let submission = fabric
        .request_dpc_submission(DpcSubmissionSource::Dmem, 0x100, 0x128)
        .unwrap()
        .expect("an unfrozen DPC submission is admitted");
    let retires = LONG + 1;
    let ticket = fabric
        .hand_off_dpc_batch(submission.token, Cycles::new(retires), DpcRetirementCompletion::FullSync)
        .unwrap();
    let scheduled = fabric.outstanding_dpc_retirement();
    request_at(&mut fabric, REQUEST);
    assert_eq!(fabric.outstanding_dpc_retirement(), scheduled);
    assert_eq!(
        events(&fabric),
        [(EARLY, ScheduledDeviceEventKind::Sp), (retires, ScheduledDeviceEventKind::DpcRetire)]
    );
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
    assert_eq!(advance(&mut fabric, retires - 1), [SP_DONE]);
    assert!(!fabric.interrupt_pending(InterruptSource::Dp));
    assert_eq!(advance(&mut fabric, retires), [DP_DONE]);
}

/// Without a batch, a FullSync is reported one cycle after the SP and holds the only
/// DP slot until then. Left behind, it would refuse the next task's FullSync.
#[test]
fn yield_request_keeps_the_dp_one_cycle_behind_the_sp() {
    for plan in [
        RcpTaskCompletionPlan::SpThenDpFullSync,
        RcpTaskCompletionPlan::SpThenDpFullSync.by_self_halt(),
    ] {
        let mut fabric = start(plan, &[], FINISH_EARLY);
        fabric = reload(&mut fabric);
        request_at(&mut fabric, REQUEST);
        advance(&mut fabric, EARLY);
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::Halted);
        assert!(!fabric.interrupt_pending(InterruptSource::Dp));
        assert_eq!(advance(&mut fabric, EARLY + 1), [DP_DONE]);
        assert_eq!(events(&fabric), []);
        fabric.start_rcp_task(RcpTaskCompletionPlan::SpThenDpFullSync).unwrap();
    }
}

/// A task owns the FullSync of its own plan, from its start to its completion or halt.
#[test]
fn a_full_sync_is_owned_while_its_task_is_pending() {
    let owned = |fabric: &mut Fabric| fabric.evidence_snapshot().sp_full_sync_token;
    let plan = RcpTaskCompletionPlan::SpThenDpFullSync;
    for halted in [false, true] {
        for plan in [plan, plan.by_self_halt()] {
            let mut fabric = start(plan, &[], FINISH_EARLY);
            let dp = fabric.evidence_snapshot().pending_dp_token;
            assert!(dp.is_some());
            assert_eq!(owned(&mut fabric), dp);
            if halted {
                write_status(&mut fabric, SP_SET_HALT);
            } else {
                advance(&mut fabric, LONG);
            }
            assert_eq!(owned(&mut fabric), None);
            assert_eq!(fabric.evidence_snapshot().pending_dp_token, dp);
        }
    }
    let mut fabric = long_task(FINISH_EARLY);
    fabric.start_dp_full_sync(Cycles::new(LONG + 1)).unwrap();
    assert_eq!(owned(&mut fabric), None);
}

/// SET_HALT cancels a task but not the FullSync it left at the RDP. The task that
/// replaces it may end one cycle before that FullSync, which is still not its own.
#[test]
fn yield_request_leaves_the_full_sync_of_a_replaced_task() {
    const DP: u64 = 50_001;
    for saved in [false, true] {
        let mut fabric = fabric();
        fabric.sp_status = 0;
        let plan = RcpTaskCompletionPlan::SpThenDpFullSync;
        fabric.start_whole_run_rcp_task(plan, Cycles::new(DP - 1), &[], FINISH_EARLY).unwrap();
        advance(&mut fabric, 1_000);
        fabric.write_mmio(SP_STATUS_REG, SP_SET_HALT).unwrap();
        fabric.write_mmio(SP_STATUS_REG, SP_CLR_HALT).unwrap();
        let plan = RcpTaskCompletionPlan::SpOnly;
        fabric.start_whole_run_rcp_task(plan, Cycles::new(DP - 1_001), &[], FINISH_EARLY).unwrap();
        if saved {
            fabric = reload(&mut fabric);
        }
        request_at(&mut fabric, 2_000);
        assert_eq!(advance(&mut fabric, 2_000 + DELAY), [SP_DONE]);
        assert!(advance(&mut fabric, DP - 1).is_empty());
        assert!(!fabric.interrupt_pending(InterruptSource::Dp));
        assert_eq!(fabric.preflight_dp_full_sync(Cycles::new(1)), Err(DeviceFault::DpBusy));
        assert_eq!(advance(&mut fabric, DP), [DP_DONE]);
    }
}

/// Nor is a FullSync of the CPU's own DPC range, whichever of the two came first.
#[test]
fn yield_request_leaves_a_full_sync_without_a_task() {
    for dp_first in [true, false] {
        let mut fabric = fabric();
        fabric.sp_status = 0;
        let full_sync = |fabric: &mut Fabric| {
            fabric.start_dp_full_sync(Cycles::new(LONG + 1)).unwrap();
        };
        if dp_first {
            full_sync(&mut fabric);
        }
        let plan = RcpTaskCompletionPlan::SpOnly;
        fabric.start_whole_run_rcp_task(plan, Cycles::new(LONG), &[], FINISH_EARLY).unwrap();
        if !dp_first {
            full_sync(&mut fabric);
        }
        request_at(&mut fabric, REQUEST);
        assert_eq!(
            events(&fabric),
            [(EARLY, ScheduledDeviceEventKind::Sp), (LONG + 1, ScheduledDeviceEventKind::Dp)],
            "FullSync first: {dp_first}"
        );
    }
}

#[test]
fn yield_request_never_delays_completion() {
    for left in [1, DELAY - 1, DELAY] {
        let mut fabric = long_task(FINISH_EARLY);
        request_at(&mut fabric, LONG - left);
        assert_eq!(events(&fabric), [(LONG, ScheduledDeviceEventKind::Sp)], "{left} left");
    }
    let mut fabric = long_task(FINISH_EARLY);
    request_at(&mut fabric, LONG - DELAY - 1);
    assert_eq!(events(&fabric), [(LONG - 1, ScheduledDeviceEventKind::Sp)]);
    // Asking again does not put it off.
    request_at(&mut fabric, LONG - DELAY + 5);
    assert_eq!(events(&fabric), [(LONG - 1, ScheduledDeviceEventKind::Sp)]);
}

#[test]
fn yield_request_after_completion_is_inert() {
    let mut fabric = long_task(FINISH_EARLY);
    assert_eq!(advance(&mut fabric, LONG), [SP_DONE]);
    let mut before = fabric.evidence_snapshot();
    write_status(&mut fabric, SP_SET_YIELD);
    before.guest.sp_status |= SP_STATUS_YIELD;
    assert_eq!(fabric.evidence_snapshot(), before);

    // Nor does the answer of one task pass to the next.
    fabric.start_rcp_task_with_latency(RcpTaskCompletionPlan::SpOnly, Cycles::new(LONG)).unwrap();
    write_status(&mut fabric, SP_SET_YIELD);
    assert_eq!(fabric.sp_halt_wait(), SpHaltWait::CompletesAt(at(2 * LONG)));
}

#[test]
fn no_yield_run_is_unchanged() {
    let writes = [write(7, SP_SET_YIELDED), write(LONG / 2, SET_SIG2)];
    let run = |answer| {
        let mut fabric = start(RcpTaskCompletionPlan::SpThenDpFullSync, &writes, answer);
        let mut seen = vec![format!("{:?}", events(&fabric))];
        for to in [6, 7, REQUEST, LONG / 2, LONG, LONG + 1] {
            let told = advance(&mut fabric, to);
            // Any other status write leaves it alone, too.
            write_status(&mut fabric, SP_CLR_INTR | SP_CLR_YIELD);
            seen.push(format!("{told:?} {:?} {:?}", events(&fabric), fabric.snapshot()));
        }
        let end = fabric.evidence_snapshot();
        seen.push(format!("{:?} {end:?}", fabric.trace()));
        seen
    };
    assert_eq!(run(FINISH_EARLY), run(SpYieldResponse::RunsToCompletion));
}

#[test]
fn runs_to_completion_task_ignores_yield() {
    let mut whole = long_task(SpYieldResponse::RunsToCompletion);
    let mut begun = fabric();
    begun.begin_rcp_task().unwrap();
    begun.finish_rcp_task(RcpTaskCompletionPlan::SpOnly, Cycles::new(LONG)).unwrap();
    for fabric in [&mut whole, &mut begun] {
        request_at(fabric, REQUEST);
        assert_eq!(events(fabric), [(LONG, ScheduledDeviceEventKind::Sp)]);
        assert_eq!(advance(fabric, LONG), [SP_DONE]);
    }
    // A task still between slices has no completion to move.
    let mut open = fabric();
    open.begin_rcp_task().unwrap();
    request_at(&mut open, REQUEST);
    assert_eq!(open.sp_halt_wait(), SpHaltWait::RunningUnscheduled);
}

#[test]
fn clearing_sig0_does_not_trigger() {
    for command in [SP_CLR_YIELD, SP_CLR_YIELD | SP_SET_YIELD, SP_SET_YIELDED, SET_SIG2, SP_SET_INTR] {
        let mut fabric = long_task(FINISH_EARLY);
        advance(&mut fabric, REQUEST);
        write_status(&mut fabric, command);
        assert_eq!(events(&fabric), [(LONG, ScheduledDeviceEventKind::Sp)], "{command:#x}");
    }
}

/// SIG0 is only a request when the CPU sets it.
#[test]
fn sig0_set_by_the_rsp_is_no_request() {
    let writes = [write(REQUEST, SP_SET_YIELD)];
    let mut fabric = start(RcpTaskCompletionPlan::SpOnly, &writes, FINISH_EARLY);
    advance(&mut fabric, REQUEST);
    assert_eq!(fabric.sp_status(), SP_STATUS_YIELD);
    assert_eq!(events(&fabric), [(LONG, ScheduledDeviceEventKind::Sp)]);
}

#[test]
fn yield_then_halt_cancels_cleanly() {
    let writes = [write(LONG / 2, SET_SIG2)];
    for together in [false, true] {
        let mut fabric = start(RcpTaskCompletionPlan::SpOnly, &writes, FINISH_EARLY);
        advance(&mut fabric, REQUEST);
        if together {
            write_status(&mut fabric, SP_SET_YIELD | SP_SET_HALT);
        } else {
            write_status(&mut fabric, SP_SET_YIELD);
            write_status(&mut fabric, SP_SET_HALT);
        }
        assert_eq!(events(&fabric), []);
        assert_eq!(fabric.evidence_snapshot().sp_yield_response, SpYieldResponse::RunsToCompletion);
        assert!(advance(&mut fabric, LONG + 1).is_empty());
        assert_eq!(fabric.sp_status(), SP_STATUS_HALT | SP_STATUS_YIELD);
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));
        fabric.start_rcp_task(RcpTaskCompletionPlan::SpOnly).unwrap();
    }
}

#[test]
fn early_completion_round_trips_snapshot() {
    let writes = [write(LONG / 2, SET_SIG2)];
    let run = |save_before: bool, save_after: bool| {
        let mut fabric = start(RcpTaskCompletionPlan::SpOnly, &writes, FINISH_EARLY);
        advance(&mut fabric, REQUEST);
        if save_before {
            fabric = reload(&mut fabric);
        }
        write_status(&mut fabric, SP_SET_YIELD);
        if save_after {
            fabric = reload(&mut fabric);
        }
        assert!(advance(&mut fabric, EARLY - 1).is_empty());
        assert_eq!(advance(&mut fabric, EARLY), [SP_DONE]);
        fabric.evidence_snapshot()
    };
    let unsaved = run(false, false);
    assert_eq!(unsaved.guest.now, at(EARLY));
    assert_eq!(run(true, false), unsaved, "saved before the request");
    assert_eq!(run(false, true), unsaved, "saved after the request");
}
