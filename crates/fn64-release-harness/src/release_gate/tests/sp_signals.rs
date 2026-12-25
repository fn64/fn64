use super::*;
use fn64_runtime::{
    device::SpSignalWrite, rdram::Rdram, DeviceFabric, EmulatedInstant, InMemoryRom, PiDma,
    RcpPiTiming, RcpTaskCompletionPlan, ScheduledDeviceEventKind::SpSignal, SP_CLR_YIELD,
    SP_SET_YIELD,
};

fn running() -> DeviceFabric<InMemoryRom, RcpPiTiming> {
    running_to(RcpTaskCompletionPlan::SpOnly)
}

fn running_to(plan: RcpTaskCompletionPlan) -> DeviceFabric<InMemoryRom, RcpPiTiming> {
    let mut fabric = DeviceFabric::new(PiDma::new(InMemoryRom::new(Vec::new())), RcpPiTiming);
    fabric
        .start_rcp_task_with_signals(
            plan,
            Cycles::new(48),
            &[
                (4, SP_SET_YIELD),
                (45, SP_CLR_YIELD),
                (45, SP_SET_YIELD),
                (48, SP_CLR_YIELD),
            ]
            .map(|(offset, command)| SpSignalWrite {
                offset: Cycles::new(offset),
                command,
            }),
        )
        .unwrap();
    fabric
        .advance_to(EmulatedInstant::new(42), &mut Rdram::new(4096))
        .unwrap();
    fabric
}

#[test]
fn current_capture_and_retained_verification_allow_pending_signals() {
    let mut fabric = running();
    let state = fabric.evidence_snapshot();
    assert_eq!(state.scheduled_events.len(), 4);
    assert!(matches!(
        operational_state_component_digests_v1(state.clone(), executor_snapshot(), host_snapshot()),
        Err(GateError::LegacyPendingSpSignalWrites)
    ));
    verify_capture(state);
    let mut memory = Rdram::new(4096);
    fabric
        .advance_to(EmulatedInstant::new(45), &mut memory)
        .unwrap();
    let partial = fabric.evidence_snapshot();
    assert_eq!(partial.scheduled_events.len(), 2);
    try_encode_device_component_v16(partial).unwrap();
    fabric
        .advance_to(EmulatedInstant::new(48), &mut memory)
        .unwrap();
    let done = fabric.evidence_snapshot();
    assert!(done.scheduled_events.is_empty());
    assert_eq!(done.pending_sp_token, None);
    try_encode_device_component_v19_for_operational_v1(done).unwrap();
}

#[test]
fn current_wire_binds_command_order_time_sequence_and_owner() {
    let state = running().evidence_snapshot();
    let encoded = try_encode_device_component_v16(state.clone()).unwrap();
    let changed = |edit: fn(&mut DeviceEvidenceSnapshot)| {
        let mut other = state.clone();
        edit(&mut other);
        assert_ne!(encoded, try_encode_device_component_v16(other).unwrap());
    };
    changed(|s| s.scheduled_events[0].kind = SpSignal(SP_SET_YIELD));
    changed(|s| {
        s.scheduled_events[0].kind = SpSignal(SP_SET_YIELD);
        s.scheduled_events[1].kind = SpSignal(SP_CLR_YIELD);
    });
    changed(|s| s.scheduled_events[0].at = EmulatedInstant::new(44));
    changed(|s| {
        s.scheduled_events
            .retain(|e| !matches!(e.kind, SpSignal(_)))
    });
    changed(|s| {
        s.next_event_sequence += 1;
        *s.pending_sp_token.as_mut().unwrap() += 1;
        for event in &mut s.scheduled_events {
            event.token += 1;
            event.sequence += 1;
        }
    });
}

#[test]
fn reject_stale_malformed_or_detached_signal_events() {
    let state = running().evidence_snapshot();
    let reject = |edit: fn(&mut DeviceEvidenceSnapshot)| {
        let mut other = state.clone();
        edit(&mut other);
        assert!(matches!(
            try_encode_device_component_v16(other),
            Err(GateError::InvalidSpSignalWrites)
        ));
    };
    reject(|s| s.pending_sp_token = None);
    reject(|s| s.guest.sp_busy = false);
    reject(|s| s.next_event_sequence -= 1);
    reject(|s| s.scheduled_events[0].kind = SpSignal(0));
    reject(|s| s.scheduled_events[0].kind = SpSignal(SP_SET_YIELD | 1));
    reject(|s| s.scheduled_events[0].at = EmulatedInstant::new(s.guest.now.get() - 1));
    reject(|s| s.scheduled_events[0].token += 1);
    reject(|s| s.scheduled_events[1].sequence += 1);
    reject(|s| s.scheduled_events.swap(0, 1));
    reject(|s| s.scheduled_events.swap(2, 3));
    reject(|s| s.scheduled_events[3].token += 1);
    reject(|s| {
        s.scheduled_events.pop();
    });
}

#[test]
fn a_task_that_halts_itself_is_captured_with_and_without_signals() {
    let mut fabric = running_to(RcpTaskCompletionPlan::SelfHaltOnly);
    let state = fabric.evidence_snapshot();
    assert_eq!(
        state.scheduled_events[3].kind,
        SpSignal(fn64_runtime::device::SP_SET_HALT)
    );
    verify_capture(state.clone());
    let reject = |edit: fn(&mut DeviceEvidenceSnapshot)| {
        let mut other = state.clone();
        edit(&mut other);
        assert!(matches!(
            try_encode_device_component_v16(other),
            Err(GateError::InvalidSpSignalWrites)
        ));
    };
    reject(|s| s.scheduled_events[3].token += 1);
    reject(|s| s.scheduled_events[3].sequence += 1);
    reject(|s| s.scheduled_events[2].kind = SpSignal(fn64_runtime::device::SP_SET_HALT));
    reject(|s| {
        s.scheduled_events.pop();
    });

    let mut memory = Rdram::new(4096);
    fabric
        .advance_to(EmulatedInstant::new(47), &mut memory)
        .unwrap();
    let last = fabric.evidence_snapshot();
    assert_eq!(last.scheduled_events.len(), 2);
    verify_capture(last);
    fabric
        .advance_to(EmulatedInstant::new(48), &mut memory)
        .unwrap();
    let done = fabric.evidence_snapshot();
    assert_eq!(
        (done.pending_sp_token, done.scheduled_events.len()),
        (None, 0)
    );

    let mut bare = DeviceFabric::new(PiDma::new(InMemoryRom::new(Vec::new())), RcpPiTiming);
    bare.start_rcp_task_with_latency(RcpTaskCompletionPlan::SelfHaltOnly, Cycles::new(9))
        .unwrap();
    verify_capture(bare.evidence_snapshot());
}

fn verify_capture(state: DeviceEvidenceSnapshot) {
    let digest = complete_digest_with_device(state);
    let report = ReleaseGateReport::new(
        "mid-task",
        b"synthetic",
        digest,
        observations(),
        vec![ClosurePath {
            name: "cpu".to_owned(),
            observations: 1,
            status: ClosurePathStatus::ExercisedZeroUnsupported,
            unsupported: Vec::new(),
        }],
    )
    .unwrap();
    let retained: ReleaseGateReport =
        serde_json::from_slice(&serde_json::to_vec(&report).unwrap()).unwrap();
    assert_eq!(retained.schema, "fn64.release-gate.v37");
    retained.verify_integrity().unwrap();
}

// An earlier event can move the clock to the SI input gate, leaving the
// signal queued at exactly "now" behind the uncommitted SI transaction.
fn capture_at_si_gate(
    first: fn(&mut DeviceFabric<InMemoryRom, RcpPiTiming>) -> fn64_runtime::InterruptSource,
) {
    use fn64_runtime::{DeviceNotification, InterruptSource, SiDmaKind, SP_STATUS_YIELD};

    let mut fabric = DeviceFabric::new(PiDma::new(InMemoryRom::new(Vec::new())), RcpPiTiming);
    let mut memory = Rdram::new(4096);
    let source = first(&mut fabric);
    let at = EmulatedInstant::new(7);
    let request = SiDmaRequest {
        kind: SiDmaKind::ControllerRead,
        dram_addr: RdramAddr::from_offset(0),
    };
    fabric.set_si_latency(Cycles::new(7));
    fabric.start_controller_si_dma(request, [0; 64]).unwrap();
    fabric
        .start_rcp_task_with_signals(
            RcpTaskCompletionPlan::SpOnly,
            Cycles::new(9),
            &[SpSignalWrite {
                offset: Cycles::new(7),
                command: SP_SET_YIELD,
            }],
        )
        .unwrap();
    let mut polls = 0;
    for attempt in 0..2 {
        let committed = fabric
            .advance_to_with_pif_gated(at, &mut memory, |_, _, _| unreachable!(), |_, _| false)
            .unwrap();
        assert_eq!(committed.len(), usize::from(attempt == 0));
        let state = fabric.evidence_snapshot();
        assert!(fabric.interrupt_pending(source));
        assert_eq!(state.guest.now, at);
        assert_eq!(state.scheduled_events[0].kind, ScheduledDeviceEventKind::Si);
        assert_eq!(state.scheduled_events[1].kind, SpSignal(SP_SET_YIELD));
        assert_eq!(state.scheduled_events[1].at, at);
        assert_eq!(state.guest.sp_status & SP_STATUS_YIELD, 0);
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));
        assert!(matches!(
            try_encode_device_component_v19_for_operational_v1(state.clone()),
            Err(GateError::LegacyPendingSpSignalWrites)
        ));
        verify_capture(state);
    }
    let committed = fabric
        .advance_to_with_pif(at, &mut memory, |_, _, _| polls += 1)
        .unwrap();
    assert_eq!(committed, [DeviceNotification::SiDmaComplete(request)]);
    assert_ne!(fabric.sp_status() & SP_STATUS_YIELD, 0);
    assert!(!fabric.interrupt_pending(InterruptSource::Sp));
    fabric.write_sp_status(SP_CLR_YIELD);
    for cycle in [7, 9] {
        fabric
            .advance_to_with_pif(EmulatedInstant::new(cycle), &mut memory, |_, _, _| {
                polls += 1
            })
            .unwrap();
        assert_eq!(fabric.sp_status() & SP_STATUS_YIELD, 0);
        assert_eq!(fabric.interrupt_pending(InterruptSource::Sp), cycle == 9);
    }
    assert_eq!(polls, 1);
}

#[test]
fn dp_before_held_si_permits_same_cycle_signal_capture() {
    capture_at_si_gate(|fabric| {
        fabric.start_dp_full_sync(Cycles::new(7)).unwrap();
        fn64_runtime::InterruptSource::Dp
    });
}

#[test]
fn vi_before_held_si_permits_same_cycle_signal_capture() {
    capture_at_si_gate(|fabric| {
        fabric.arm_vi(Cycles::new(7)).unwrap();
        fn64_runtime::InterruptSource::Vi
    });
}
