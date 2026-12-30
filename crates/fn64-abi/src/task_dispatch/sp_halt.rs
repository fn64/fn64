use super::*;

/// Suppress duplicate DP FullSync scheduling on any HLE continuation exit path
/// (`SIG0` yield, resumed completion, or CPU `SP_SET_HALT`) once the task's
/// cumulative `DpFullSyncStatus::Reached` has already been scheduled.
pub(super) fn unscheduled_hle_dp_full_sync(
    full_sync: fn64_render::DpFullSyncStatus,
    already_scheduled: bool,
) -> fn64_render::DpFullSyncStatus {
    if already_scheduled {
        fn64_render::DpFullSyncStatus::NotReached
    } else {
        full_sync
    }
}

/// Settle all in-flight SP task ownership when the guest CPU issues an
/// effective `SP_SET_HALT` (`SP_SET_HALT` without `SP_CLR_HALT`).
///
/// The device fabric has already set `SP_STATUS_HALT` and canceled any
/// scheduled `DeviceEvent::Sp` / `DeviceEvent::SpSignal` events. This helper
/// releases any corresponding host-side SP task continuation:
/// 1. A suspended LLE polling phase (`POLLING`), and
/// 2. A running resumable HLE graphics continuation (`HLE_RENDER_CONTINUATION`
///    in `Running` phase), leaving `Suspended` (yielded) continuations intact.
pub(crate) fn cancel_in_flight_sp_work_on_cpu_halt() {
    cancel_lle_poll_on_cpu_halt();
    cancel_running_hle_continuation_on_cpu_halt();
}

fn cancel_running_hle_continuation_on_cpu_halt() {
    let pending = HLE_RENDER_CONTINUATION.with(|cell| {
        let mut slot = cell.borrow_mut();
        match slot.as_ref() {
            Some(pending) if pending.phase == HleRenderContinuationPhase::Running => slot.take(),
            _ => None,
        }
    });
    let Some(mut pending) = pending else {
        return;
    };

    let cancel_err = RENDER_BACKEND.with(|cell| {
        cell.borrow_mut().as_mut().and_then(|backend| {
            backend
                .backend_mut("cancel HLE continuation on CPU SP_SET_HALT")
                .cancel_task_continuation(pending.token)
                .err()
        })
    });
    if let Some(error) = cancel_err {
        crate::guest_crash::raise_guest_fault(
            "sp_set_halt",
            format!("CPU SP_SET_HALT failed to cancel HLE continuation: {error}"),
        );
    }

    if unscheduled_hle_dp_full_sync(pending.dp_full_sync, pending.dp_full_sync_scheduled)
        == fn64_render::DpFullSyncStatus::Reached
    {
        if let Err(error) = crate::pi::start_live_dp_full_sync() {
            crate::guest_crash::raise_guest_fault(
                "sp_set_halt",
                format!("CPU SP_SET_HALT failed to schedule already-reached HLE DP FullSync: {error}"),
            );
        }
    }

    commit_rsp_hle_compatibility(pending.task_addr, pending.rspboot_state);
    retire_running_rsp_task_lineage(pending.task_addr, "CPU SP_SET_HALT");
    complete_emulation_thread_guest_task(
        pending.guest_task_observation.take(),
        crate::GuestRspDispatchLane::Translated,
        crate::GuestTaskRdpExecution::Unavailable,
        crate::GuestTaskOutcome::Completed,
    );
}
