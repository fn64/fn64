//! Authoritative SI/PIF controller-poll gate: deterministic record/replay
//! identity, typed waits, and loud protocol failures. Content-free: no ROM,
//! game, or renderer; the guest side is the Controller Manager shims.

use super::*;
use crate::test_support::*;
use fn64_runtime::{
    bounded_input_loopback, ContInput, ControllerInputSource, ControllerInputWait,
    ControllerPollOrdinal, ControllerPort, ControllerPortSet, InputBundle, InputIngress,
    InputPollRequest, InputRecording, InputSourceError, NetplaySessionId, RecordingInputSource,
    ReplayInputSource,
};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::num::NonZeroUsize;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

const SESSION: NetplaySessionId = NetplaySessionId::from_bytes([0x4e; 16]);
const PAD_BASE: u32 = 0x20;
const QUEUE: u32 = 8;

fn session_ports() -> ControllerPortSet {
    ControllerPortSet::from_ports([
        ControllerPort::PORT_1,
        ControllerPort::PORT_2,
        ControllerPort::PORT_3,
    ])
}

fn ordinal(value: u64) -> ControllerPollOrdinal {
    ControllerPollOrdinal::new(value)
}

fn scripted_input(poll: u64, port: ControllerPort) -> ContInput {
    let lane = port.wire_index();
    ContInput {
        button: (((poll as u16) + 1) << 4) ^ (u16::from(lane) << 12) ^ 0x0001,
        stick_x: (poll as i8).wrapping_mul(13).wrapping_add(lane as i8),
        stick_y: (poll as i8).wrapping_mul(-5).wrapping_sub(lane as i8),
    }
}

fn scripted_bundle(poll: u64) -> InputBundle {
    InputBundle::try_new(
        SESSION,
        ordinal(poll),
        session_ports()
            .iter()
            .map(|port| (port, scripted_input(poll, port))),
    )
    .unwrap()
}

fn reset() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
}

fn write_logical_bytes(rdram: &mut [u8], offset: u32, bytes: &[u8]) {
    let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
    for (index, byte) in bytes.iter().copied().enumerate() {
        view.write_u8(
            RdramAddr::from_offset(offset + u32::try_from(index).unwrap()),
            byte,
        );
    }
}

fn register_si_queue() -> RdramAddr {
    let queue = RdramAddr::from_offset(QUEUE);
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 1);
        exec.set_event_mesg(OS_EVENT_SI, queue, 0xCAFE);
    });
    queue
}

fn drain_si_completion(queue: RdramAddr) {
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(999, queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0xCAFE)
    );
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .expect("panic payload carries a message")
}

/// Delegates to a source the test keeps a handle to, so the recording can be
/// recovered after the executor-owned gate drops its box.
struct Shared<S>(Rc<RefCell<S>>);

impl<S: ControllerInputSource> ControllerInputSource for Shared<S> {
    fn take_for_poll(
        &mut self,
        request: InputPollRequest,
    ) -> Result<InputBundle, InputSourceError> {
        self.0.borrow_mut().take_for_poll(request)
    }
}

#[derive(Clone, Copy, Debug)]
enum Arrival {
    /// Input is queued before the poll starts.
    Ready,
    /// The deadline is reached `retries` times without input before it lands.
    Late { retries: u32 },
    /// The *next* poll's bundle arrives first, then this one after one wait.
    NextFirstThenLate,
}

#[derive(Clone, Copy, Debug)]
struct PollPlan {
    channels: u8,
    arrival: Arrival,
}

const PLANS: [PollPlan; 6] = [
    PollPlan {
        channels: 4,
        arrival: Arrival::Ready,
    },
    PollPlan {
        channels: 4,
        arrival: Arrival::Late { retries: 3 },
    },
    PollPlan {
        channels: 2,
        arrival: Arrival::Late { retries: 1 },
    },
    PollPlan {
        channels: 4,
        arrival: Arrival::NextFirstThenLate,
    },
    PollPlan {
        channels: 1,
        arrival: Arrival::Ready,
    },
    PollPlan {
        channels: 4,
        arrival: Arrival::Late { retries: 2 },
    },
];

#[derive(Debug, PartialEq, Eq)]
struct SessionTrace {
    poll_digests: Vec<[u8; 32]>,
    final_digest: [u8; 32],
    waits_observed: u32,
    port_reads: [u64; 4],
}

fn hash_all(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn evidence_digest(rdram: &[u8]) -> [u8; 32] {
    let fabric = with_host(|host| format!("{:?}", host.device_fabric.evidence_snapshot()));
    // `PifModel::inputs` holds only the last live host sample, which an
    // authoritative source never reads; it is excluded so the digest covers
    // simulation-visible PIF state (identities and motor latches) only.
    let pif = with_executor(|exec| {
        let snapshot = exec.pif().evidence_snapshot();
        format!("{:?}{:?}", snapshot.ports, snapshot.rumble_on)
    });
    let operations = format!("{:?}", copy_controller_operations());
    hash_all(&[
        rdram,
        fabric.as_bytes(),
        pif.as_bytes(),
        operations.as_bytes(),
    ])
}

fn read_pad(rdram: &[u8], port: usize) -> (u16, i8, i8, u8) {
    let view = fn64_runtime::RdramView::from_storage(rdram);
    let base = PAD_BASE + u32::try_from(port).unwrap() * 6;
    (
        view.read_u16(RdramAddr::from_offset(base)),
        view.read_u8(RdramAddr::from_offset(base + 2)) as i8,
        view.read_u8(RdramAddr::from_offset(base + 3)) as i8,
        view.read_u8(RdramAddr::from_offset(base + 4)),
    )
}

/// Drive one Controller Manager session through `PLANS`. `ingress` is `None`
/// for replay, which owns its input and never waits.
fn drive_session(
    ingress: Option<&InputIngress>,
    live_noise: u16,
    expected: &dyn Fn(u64) -> InputBundle,
) -> SessionTrace {
    let queue = register_si_queue();
    let submitted = RefCell::new([false; PLANS.len()]);
    let already_submitted = |poll: usize| submitted.borrow()[poll];
    let submit = |poll: usize| {
        if let Some(ingress) = ingress {
            assert!(
                !already_submitted(poll),
                "test plan submits poll {poll} twice"
            );
            submitted.borrow_mut()[poll] = true;
            ingress.try_submit(scripted_bundle(poll as u64)).unwrap();
        }
    };
    let mut rdram = vec![0u8; 0x80];
    // Each poll digest chains the previous one, so a divergence persists.
    let mut chain = [0u8; 32];
    let mut poll_digests = Vec::new();
    let mut waits_observed = 0u32;
    let mut expected_port_reads = [0u64; 4];

    for (index, plan) in PLANS.into_iter().enumerate() {
        let poll = index as u64;
        // Live host input must be ignored while an authoritative source is
        // installed; vary it so any leak changes the digest.
        set_controller_state(0, live_noise ^ (index as u16), 100, -100);
        match plan.arrival {
            Arrival::Ready if !already_submitted(index) => submit(index),
            Arrival::Ready | Arrival::Late { .. } => {}
            Arrival::NextFirstThenLate => {
                if index + 1 < PLANS.len() {
                    submit(index + 1);
                }
            }
        }
        initialize_controller_manager_for_test_channels(plan.channels);
        start_controller_poll(queue, ControllerPollKind::Read, usize::from(plan.channels)).unwrap();
        let deadline = crate::next_device_deadline().expect("SI deadline is scheduled");
        let before = (
            crate::sim_time(),
            with_host(|host| host.device_fabric.now().get()),
        );

        // A replay source owns every bundle up front and therefore never
        // waits; only the live loopback run exercises the missing-input path.
        let retries = match plan.arrival {
            _ if ingress.is_none() => 0,
            Arrival::Ready => 0,
            Arrival::Late { retries } => retries,
            Arrival::NextFirstThenLate => 1,
        };
        for attempt in 0..retries {
            let advance = crate::advance_virtual_time(deadline);
            let wait = ControllerInputWait {
                ordinal: ordinal(poll),
            };
            assert_eq!(advance.controller_input_wait(), Some(wait));
            assert_eq!(controller_input_wait(), Some(wait));
            assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(poll)));
            assert_eq!(
                (
                    crate::sim_time(),
                    with_host(|host| host.device_fabric.now().get())
                ),
                before,
                "a waiting poll {poll} attempt {attempt} moved a clock"
            );
            assert!(
                with_host(|host| host.device_fabric.pending_si_request().is_some()),
                "a waiting poll must leave its SI transaction uncommitted"
            );
            waits_observed += 1;
        }
        match plan.arrival {
            Arrival::Late { .. } => submit(index),
            Arrival::NextFirstThenLate => submit(index),
            Arrival::Ready => {}
        }

        let advance = crate::advance_virtual_time(deadline);
        assert_eq!(advance.controller_input_wait(), None);
        assert_eq!(controller_input_wait(), None);
        assert_eq!(
            authoritative_controller_poll_ordinal(),
            Some(ordinal(poll + 1)),
            "ordinal advances exactly once per committed poll"
        );
        drain_si_completion(queue);

        let mut get = ctx_zeroed();
        get.r4 = 0x8000_0000 | u64::from(PAD_BASE);
        unsafe { osContGetReadData_recomp(rdram.as_mut_ptr(), &mut get) };

        let committed = last_committed_controller_poll().expect("a poll committed");
        assert_eq!(committed.ordinal, ordinal(poll));
        assert_eq!(committed.bundle, expected(poll));
        assert_eq!(committed.at.get(), deadline);
        let read_ports: Vec<usize> = (0..usize::from(plan.channels).min(3)).collect();
        assert_eq!(
            committed
                .ports_read
                .iter()
                .map(ControllerPort::index)
                .collect::<Vec<_>>(),
            read_ports
        );
        for port in &read_ports {
            expected_port_reads[*port] += 1;
            let input = expected(poll)
                .input(ControllerPort::try_from(*port).unwrap())
                .unwrap();
            assert_eq!(
                read_pad(&rdram, *port),
                (input.button, input.stick_x, input.stick_y, 0),
                "poll {poll} port {port} must read the latched bundle, not live input"
            );
            assert_eq!(
                committed.port_read_ordinals[*port].get() + 1,
                expected_port_reads[*port]
            );
        }

        let pif = with_host(|host| *host.device_fabric.pif_ram());
        let committed_text = format!("{committed:?}");
        chain = hash_all(&[
            &chain,
            &poll.to_le_bytes(),
            &crate::sim_time().to_le_bytes(),
            &pif,
            committed_text.as_bytes(),
            &rdram,
        ]);
        poll_digests.push(chain);
    }

    let port_reads = std::array::from_fn(|port| {
        authoritative_polls_port_reads(ControllerPort::try_from(port).unwrap())
    });
    assert_eq!(port_reads, expected_port_reads);
    SessionTrace {
        poll_digests,
        final_digest: hash_all(&[&chain, &evidence_digest(&rdram)]),
        waits_observed,
        port_reads,
    }
}

fn authoritative_polls_port_reads(port: ControllerPort) -> u64 {
    with_authoritative_polls(|state| state.polls.port_read_ordinal(port).get())
        .expect("authoritative source installed")
}

fn initialize_controller_manager_for_test_channels(channels: u8) {
    with_host(|host| {
        if !host.controller_manager.initialized {
            assert!(host.controller_manager.initialize());
        }
        host.controller_manager.set_channels(channels);
    });
}

fn record_session(live_noise: u16) -> (SessionTrace, InputRecording) {
    reset();
    let (ingress, brokered) = bounded_input_loopback(
        SESSION,
        session_ports(),
        NonZeroUsize::new(8).unwrap(),
        ControllerPollOrdinal::ZERO,
    )
    .unwrap();
    let recording = Rc::new(RefCell::new(
        RecordingInputSource::new(
            brokered,
            SESSION,
            session_ports(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap(),
    ));
    let guard = AuthoritativeControllerInput::install(
        Box::new(Shared(Rc::clone(&recording))),
        SESSION,
        session_ports(),
        ControllerPollOrdinal::ZERO,
    )
    .unwrap();
    let trace = drive_session(Some(&ingress), live_noise, &scripted_bundle);
    drop(guard);
    let (_, recording) = Rc::try_unwrap(recording)
        .ok()
        .expect("gate released its source handle")
        .into_inner()
        .into_parts();
    (trace, recording)
}

fn replay_session(
    recording: InputRecording,
    live_noise: u16,
    expected: &dyn Fn(u64) -> InputBundle,
) -> SessionTrace {
    reset();
    let guard = AuthoritativeControllerInput::install(
        Box::new(ReplayInputSource::new(recording)),
        SESSION,
        session_ports(),
        ControllerPollOrdinal::ZERO,
    )
    .unwrap();
    let trace = drive_session(None, live_noise, expected);
    drop(guard);
    trace
}

fn scripted_recording() -> InputRecording {
    let mut recording =
        InputRecording::new(SESSION, session_ports(), ControllerPollOrdinal::ZERO).unwrap();
    for poll in 0..PLANS.len() as u64 {
        recording.append(scripted_bundle(poll)).unwrap();
    }
    recording
}

#[test]
fn netplay_record_replay_is_byte_identical_across_multi_port_polls_and_missing_waits() {
    let (recorded, recording) = record_session(0xA5A5);
    assert_eq!(recording.bundles().len(), PLANS.len());
    for (poll, bundle) in recording.bundles().iter().enumerate() {
        assert_eq!(*bundle, scripted_bundle(poll as u64));
    }
    // Waits happened (3 + 1 + 1 + 2) and recorded nothing for themselves.
    assert_eq!(recorded.waits_observed, 7);
    // Global ordinal advanced 6 times while per-port counts diverged.
    assert_eq!(recorded.port_reads, [6, 5, 4, 0]);

    let replayed = replay_session(recording, 0x1234, &scripted_bundle);
    assert_eq!(replayed.waits_observed, 0, "replay never waits");
    assert_eq!(replayed.poll_digests, recorded.poll_digests);
    assert_eq!(replayed.final_digest, recorded.final_digest);
    assert_eq!(replayed.port_reads, recorded.port_reads);

    // Live input restored once the authoritative source is dropped.
    assert_eq!(authoritative_controller_poll_ordinal(), None);
    assert_eq!(controller_input_wait(), None);
}

#[test]
fn netplay_one_bit_input_perturbation_diverges_at_exactly_the_perturbed_poll() {
    let (recorded, _) = record_session(0);

    let perturb = |poll: u64| {
        let mut bundle = scripted_bundle(poll);
        if poll == 3 {
            let mut inputs: Vec<_> = bundle.inputs().collect();
            inputs[1].1.button ^= 0x0001;
            bundle = InputBundle::try_new(SESSION, ordinal(poll), inputs).unwrap();
        }
        bundle
    };
    let mut perturbed =
        InputRecording::new(SESSION, session_ports(), ControllerPollOrdinal::ZERO).unwrap();
    for poll in 0..PLANS.len() as u64 {
        perturbed.append(perturb(poll)).unwrap();
    }
    let replayed = replay_session(perturbed, 0, &perturb);
    assert_eq!(replayed.poll_digests[..3], recorded.poll_digests[..3]);
    for poll in 3..PLANS.len() {
        assert_ne!(
            replayed.poll_digests[poll], recorded.poll_digests[poll],
            "poll {poll} must reflect the one-bit change"
        );
    }
    assert_ne!(replayed.final_digest, recorded.final_digest);
}

/// Returns the panic message and the still-installed guard so the caller can
/// inspect the poisoned gate before dropping it.
fn run_until_poll_panics(
    source: Box<dyn ControllerInputSource>,
    ports: ControllerPortSet,
) -> (String, AuthoritativeControllerInput) {
    reset();
    let queue = register_si_queue();
    let guard = AuthoritativeControllerInput::install(source, SESSION, ports, ordinal(0)).unwrap();
    initialize_controller_manager_for_test_channels(4);
    start_controller_poll(queue, ControllerPollKind::Read, 4).unwrap();
    let deadline = crate::next_device_deadline().unwrap();
    let before = crate::sim_time();
    let outcome = catch_unwind(AssertUnwindSafe(|| crate::advance_virtual_time(deadline)));
    assert_eq!(
        crate::sim_time(),
        before,
        "a rejected poll must not advance time"
    );
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(0)));
    (
        panic_message(outcome.expect_err("poll admission must trap loudly")),
        guard,
    )
}

#[test]
fn netplay_replay_exhaustion_is_the_exact_typed_error_and_terminal() {
    let mut recording =
        InputRecording::new(SESSION, session_ports(), ControllerPollOrdinal::ZERO).unwrap();
    recording.append(scripted_bundle(0)).unwrap();
    reset();
    let queue = register_si_queue();
    let _guard = AuthoritativeControllerInput::install(
        Box::new(ReplayInputSource::new(recording)),
        SESSION,
        session_ports(),
        ordinal(0),
    )
    .unwrap();
    initialize_controller_manager_for_test_channels(4);

    start_controller_poll(queue, ControllerPollKind::Read, 4).unwrap();
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
    drain_si_completion(queue);
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(1)));

    start_controller_poll(queue, ControllerPollKind::Read, 4).unwrap();
    let deadline = crate::next_device_deadline().unwrap();
    let message = panic_message(
        catch_unwind(AssertUnwindSafe(|| crate::advance_virtual_time(deadline)))
            .expect_err("exhausted replay must trap"),
    );
    let expected = InputSourceError::ReplayExhausted {
        ordinal: ordinal(1),
    };
    assert!(message.contains(&expected.to_string()), "{message}");
    assert_eq!(authoritative_controller_input_failure(), Some(expected));
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(1)));
    // Terminal: the same error again, never a fall back to live input.
    let again = panic_message(
        catch_unwind(AssertUnwindSafe(|| crate::advance_virtual_time(deadline)))
            .expect_err("poisoned source stays poisoned"),
    );
    assert!(again.contains(&expected.to_string()), "{again}");
}

#[test]
fn netplay_wrong_session_and_wrong_port_set_replay_fail_with_exact_typed_errors() {
    let other_session = NetplaySessionId::from_bytes([0x6b; 16]);
    let mut foreign = InputRecording::new(other_session, session_ports(), ordinal(0)).unwrap();
    foreign
        .append(
            InputBundle::try_new(
                other_session,
                ordinal(0),
                session_ports().iter().map(|p| (p, ContInput::default())),
            )
            .unwrap(),
        )
        .unwrap();
    let (message, guard) =
        run_until_poll_panics(Box::new(ReplayInputSource::new(foreign)), session_ports());
    let expected = InputSourceError::WrongSession {
        expected: other_session,
        found: SESSION,
    };
    assert!(message.contains(&expected.to_string()), "{message}");
    assert_eq!(authoritative_controller_input_failure(), Some(expected));
    drop(guard);

    let narrow = ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2]);
    let mut two_port = InputRecording::new(SESSION, narrow, ordinal(0)).unwrap();
    two_port
        .append(
            InputBundle::try_new(
                SESSION,
                ordinal(0),
                narrow.iter().map(|p| (p, ContInput::default())),
            )
            .unwrap(),
        )
        .unwrap();
    let (message, _guard) =
        run_until_poll_panics(Box::new(ReplayInputSource::new(two_port)), session_ports());
    let expected = InputSourceError::WrongPorts {
        expected: narrow,
        found: session_ports(),
    };
    assert!(message.contains(&expected.to_string()), "{message}");
    assert_eq!(authoritative_controller_input_failure(), Some(expected));
}

#[test]
fn netplay_duplicate_and_conflicting_ingress_poison_the_source_loudly() {
    let (ingress, source) = bounded_input_loopback(
        SESSION,
        session_ports(),
        NonZeroUsize::new(4).unwrap(),
        ordinal(0),
    )
    .unwrap();
    ingress.try_submit(scripted_bundle(0)).unwrap();
    let mut conflicting = scripted_bundle(0).inputs().collect::<Vec<_>>();
    conflicting[0].1.button ^= 1;
    ingress
        .try_submit(InputBundle::try_new(SESSION, ordinal(0), conflicting).unwrap())
        .unwrap();
    let (message, _guard) = run_until_poll_panics(Box::new(source), session_ports());
    let expected =
        InputSourceError::IngressRejected(fn64_runtime::BrokerSubmitError::ConflictingDuplicate {
            ordinal: ordinal(0),
        });
    assert!(message.contains(&expected.to_string()), "{message}");
    assert_eq!(authoritative_controller_input_failure(), Some(expected));
}

#[test]
fn netplay_source_bundle_for_the_wrong_ordinal_is_rejected_not_latched() {
    struct Wrong;
    impl ControllerInputSource for Wrong {
        fn take_for_poll(&mut self, _: InputPollRequest) -> Result<InputBundle, InputSourceError> {
            Ok(scripted_bundle(5))
        }
    }
    let (message, _guard) = run_until_poll_panics(Box::new(Wrong), session_ports());
    let expected = InputSourceError::UnexpectedOrdinal {
        expected: ordinal(0),
        found: ordinal(5),
    };
    assert!(message.contains(&expected.to_string()), "{message}");
    assert_eq!(authoritative_controller_input_failure(), Some(expected));
}

#[test]
fn netplay_missing_input_freezes_guest_time_ordinal_and_si_until_it_arrives() {
    reset();
    let queue = register_si_queue();
    let (ingress, source) = bounded_input_loopback(
        SESSION,
        session_ports(),
        NonZeroUsize::new(4).unwrap(),
        ordinal(0),
    )
    .unwrap();
    let _guard = AuthoritativeControllerInput::install(
        Box::new(source),
        SESSION,
        session_ports(),
        ordinal(0),
    )
    .unwrap();
    initialize_controller_manager_for_test_channels(4);
    // Live input must not become a substitute for the missing poll.
    set_controller_state(0, 0xFFFF, 127, 127);

    let guest_ran = Rc::new(Cell::new(false));
    let flag = Rc::clone(&guest_ran);
    spawn_test_thread(360, 10, move || flag.set(true));

    start_controller_poll(queue, ControllerPollKind::Read, 4).unwrap();
    let deadline = crate::next_device_deadline().unwrap();
    let wait = ControllerInputWait {
        ordinal: ordinal(0),
    };
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        Some(wait)
    );

    // Exact interleaving: input missing at the SI deadline, then the host asks
    // the scheduler for a step. The held time target must be retried first,
    // so no guest observes an instant the replay never exposes.
    for _ in 0..3 {
        assert!(
            !crate::run_one_step(),
            "no guest may run while input is missing"
        );
        assert!(!guest_ran.get());
        assert_eq!(controller_input_wait(), Some(wait));
    }
    let mut busy = ctx_zeroed();
    unsafe { __osSiDeviceBusy_recomp(std::ptr::null_mut(), &mut busy) };
    assert_eq!(busy.r2, 1, "the SI transaction stays uncommitted and busy");
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(999, queue, false)),
        fn64_runtime::RecvMesgOutcome::WouldBlock,
        "no SI completion before the poll commits"
    );
    assert_eq!(last_committed_controller_poll(), None);
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(0)));

    ingress.try_submit(scripted_bundle(0)).unwrap();
    assert!(
        crate::run_one_step(),
        "input arrived: held target commits, guest runs"
    );
    assert!(guest_ran.get());
    assert_eq!(controller_input_wait(), None);
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(1)));
    drain_si_completion(queue);
    let committed = last_committed_controller_poll().unwrap();
    assert_eq!(committed.bundle, scripted_bundle(0));
    assert_eq!(committed.at.get(), deadline);
}

/// The block clock steps an HLE chunk at each host request and remembers that
/// across a missing poll. The issue clock does neither, so the state digest is
/// available whichever way the host resumes.
#[cfg(feature = "recomp-rs")]
#[test]
fn a_missing_poll_leaves_no_host_step_behind_on_the_issue_clock() {
    use fn64_cpu_runtime::cpi::{set_issue_timing, TransferPolicy};
    for (clock, stepped) in [(None, true), (Some(TransferPolicy::Carry), false)] {
        reset();
        set_issue_timing(clock);
        let queue = register_si_queue();
        let (_ingress, source) = bounded_input_loopback(
            SESSION,
            session_ports(),
            NonZeroUsize::new(4).unwrap(),
            ordinal(0),
        )
        .unwrap();
        let _guard = AuthoritativeControllerInput::install(
            Box::new(source),
            SESSION,
            session_ports(),
            ordinal(0),
        )
        .unwrap();
        initialize_controller_manager_for_test_channels(4);
        start_controller_poll(queue, ControllerPollKind::Read, 4).unwrap();
        let deadline = crate::next_device_deadline().unwrap();
        let held = crate::advance_virtual_time(deadline).controller_input_wait();
        assert!(held.is_some());
        assert_eq!(take_hle_stepped_before_wait(), stepped);
    }
    set_issue_timing(None);
}

#[test]
fn netplay_guest_initiated_time_advance_into_a_missing_poll_traps_instead_of_waiting() {
    reset();
    let queue = register_si_queue();
    let (_ingress, source) = bounded_input_loopback(
        SESSION,
        session_ports(),
        NonZeroUsize::new(4).unwrap(),
        ordinal(0),
    )
    .unwrap();
    let _guard = AuthoritativeControllerInput::install(
        Box::new(source),
        SESSION,
        session_ports(),
        ordinal(0),
    )
    .unwrap();
    initialize_controller_manager_for_test_channels(4);
    start_controller_poll(queue, ControllerPollKind::Read, 4).unwrap();
    let deadline = crate::next_device_deadline().unwrap();

    let message = Rc::new(RefCell::new(None));
    let slot = Rc::clone(&message);
    spawn_test_thread(361, 10, move || {
        let outcome = catch_unwind(AssertUnwindSafe(|| crate::advance_virtual_time(deadline)));
        *slot.borrow_mut() = Some(panic_message(outcome.expect_err("must trap")));
    });
    assert!(crate::run_one_step());
    let message = message.borrow().clone().expect("guest recorded the trap");
    assert!(
        message.contains("guest-initiated device-time advance"),
        "{message}"
    );
    assert!(
        message.contains("controller input for poll ordinal 0"),
        "{message}"
    );
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(0)));
}

#[test]
fn netplay_raw_pif_read_dma_is_gated_before_its_deadline() {
    reset();
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2]);
    let (ingress, source) =
        bounded_input_loopback(SESSION, ports, NonZeroUsize::new(4).unwrap(), ordinal(0)).unwrap();
    let _guard =
        AuthoritativeControllerInput::install(Box::new(source), SESSION, ports, ordinal(0))
            .unwrap();

    // Two raw read-buttons channels (tx=1, rx=4, cmd 0x01) then the 0xFE end.
    let mut block = [0u8; 64];
    for channel in 0..2 {
        let at = channel * 7;
        block[at..at + 3].copy_from_slice(&[1, 4, 0x01]);
    }
    block[14] = 0xFE;
    block[63] = 1;
    let mut rdram = vec![0u8; 0x100];
    write_logical_bytes(&mut rdram, 0, &block);
    let mut ctx = ctx_zeroed();
    ctx.r4 = 1;
    ctx.r5 = 0x8000_0000;
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
    // The write only parses the frame, so it needs no input.
    let write_deadline = crate::next_device_deadline().unwrap();
    assert_eq!(
        crate::advance_virtual_time(write_deadline).controller_input_wait(),
        None
    );
    ctx.r4 = 0;
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
    let deadline = crate::next_device_deadline().unwrap();

    let wait = ControllerInputWait {
        ordinal: ordinal(0),
    };
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        Some(wait)
    );
    let mut busy = ctx_zeroed();
    unsafe { __osSiDeviceBusy_recomp(std::ptr::null_mut(), &mut busy) };
    assert_eq!(busy.r2, 1);
    assert_eq!(last_committed_controller_poll(), None);

    let bundle = InputBundle::try_new(
        SESSION,
        ordinal(0),
        ports.iter().map(|p| (p, scripted_input(0, p))),
    )
    .unwrap();
    ingress.try_submit(bundle).unwrap();
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    let pif = with_host(|host| *host.device_fabric.pif_ram());
    assert_eq!(
        &pif[3..7],
        &scripted_input(0, ControllerPort::PORT_1).read_data_response()
    );
    assert_eq!(
        &pif[10..14],
        &scripted_input(0, ControllerPort::PORT_2).read_data_response()
    );
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(1)));
}

/// libultra writes the read-buttons frame once (command bit 0x01) and then
/// polls with read DMAs alone. Each read is its own poll: a distinct ordinal
/// and fresh input from the source, never the bytes the first read returned.
#[test]
fn netplay_one_parsed_frame_polls_fresh_input_on_every_read_dma() {
    reset();
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let (ingress, source) =
        bounded_input_loopback(SESSION, ports, NonZeroUsize::new(4).unwrap(), ordinal(0)).unwrap();
    let _guard =
        AuthoritativeControllerInput::install(Box::new(source), SESSION, ports, ordinal(0))
            .unwrap();
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    write_logical_bytes(&mut rdram, 0, &raw_read_packet(1));
    let mut deadline = parse_then_start_raw_pif_read(&mut rdram, 0);

    for poll in 0..2u64 {
        if poll > 0 {
            mmio_write(SI_STATUS, 0);
            start_raw_si_pif_to_dram(&mut rdram, 0);
            deadline = crate::next_device_deadline().expect("next SI read deadline");
        }
        assert_eq!(
            crate::advance_virtual_time(deadline).controller_input_wait(),
            Some(ControllerInputWait {
                ordinal: ordinal(poll)
            }),
            "read {poll} is a poll of its own"
        );
        let bundle = InputBundle::try_new(
            SESSION,
            ordinal(poll),
            [(ControllerPort::PORT_1, scripted_input(poll, ControllerPort::PORT_1))],
        )
        .unwrap();
        ingress.try_submit(bundle).unwrap();
        assert_eq!(
            crate::advance_virtual_time(deadline).controller_input_wait(),
            None
        );
        let committed = last_committed_controller_poll().expect("the read committed a poll");
        assert_eq!(committed.ordinal, ordinal(poll));
        assert_eq!(committed.at.get(), deadline);
        assert_eq!(
            read_logical_bytes(rdram.as_mut_ptr(), 3, 4),
            scripted_input(poll, ControllerPort::PORT_1).read_data_response(),
            "read {poll} copied its own input to RDRAM"
        );
    }
    assert_ne!(
        scripted_input(0, ControllerPort::PORT_1).read_data_response(),
        scripted_input(1, ControllerPort::PORT_1).read_data_response()
    );
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(2)));
}

#[test]
fn netplay_pif_read_without_an_admitted_poll_traps_instead_of_using_live_input() {
    reset();
    crate::pi::load_rom(vec![0; 0x100]);
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let (_ingress, source) =
        bounded_input_loopback(SESSION, ports, NonZeroUsize::new(2).unwrap(), ordinal(0)).unwrap();
    let _guard =
        AuthoritativeControllerInput::install(Box::new(source), SESSION, ports, ordinal(0))
            .unwrap();
    set_controller_state(0, 0x8000, 1, 2);
    let mut packet = controller_pif_command(ControllerPollKind::Read, 1);
    let message = panic_message(
        catch_unwind(AssertUnwindSafe(|| {
            crate::pi::with_pi_dma("unadmitted read", |pi_dma| {
                execute_controller_pif(Cycles::new(5), &mut packet, pi_dma)
                    .controller_operations
                    .len()
            })
        }))
        .expect_err("an unadmitted authoritative read must trap"),
    );
    assert!(message.contains("without an admitted poll"), "{message}");
}

#[test]
fn netplay_install_is_exclusive_with_itself_and_with_scripted_read_overrides() {
    reset();
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let source = || {
        Box::new(
            bounded_input_loopback(SESSION, ports, NonZeroUsize::new(2).unwrap(), ordinal(0))
                .unwrap()
                .1,
        )
    };
    let first =
        AuthoritativeControllerInput::install(source(), SESSION, ports, ordinal(0)).unwrap();
    assert!(matches!(
        AuthoritativeControllerInput::install(source(), SESSION, ports, ordinal(0)),
        Err(AuthoritativeInputInstallError::AlreadyInstalled)
    ));
    drop(first);

    let override_guard = ControllerReadOverride::install([false; 4], |_| ContInput::default());
    assert!(matches!(
        AuthoritativeControllerInput::install(source(), SESSION, ports, ordinal(0)),
        Err(AuthoritativeInputInstallError::ReadOverrideActive)
    ));
    drop(override_guard);

    assert!(matches!(
        AuthoritativeControllerInput::install(
            source(),
            SESSION,
            ControllerPortSet::empty(),
            ordinal(0)
        ),
        Err(AuthoritativeInputInstallError::Config(
            fn64_runtime::BrokerConfigError::EmptyPortSet
        ))
    ));
}

#[test]
fn netplay_scripted_recording_matches_loopback_recording_bundles() {
    let (_, recording) = record_session(7);
    assert_eq!(recording, scripted_recording());
}

// ---------------------------------------------------------------------------
// Admission ordering at a shared deadline, held targets, malformed packets.
// ---------------------------------------------------------------------------

const MI_INTERRUPT: u64 = 0xFFFF_FFFF_A430_0008;
const MI_INTERRUPT_SI: u32 = 1 << 1;
const SP_MEM_ADDR: u64 = 0xFFFF_FFFF_A404_0000;
const SP_DRAM_ADDR: u64 = 0xFFFF_FFFF_A404_0004;
const SP_WR_LEN: u64 = 0xFFFF_FFFF_A404_000C;
const SP_DMA_BUSY: u64 = 0xFFFF_FFFF_A404_0018;
const SI_STATUS: u64 = 0xFFFF_FFFF_A480_0018;
const SP_DMEM: u64 = 0xFFFF_FFFF_A400_0000;

fn mmio_read(vaddr: u64) -> u32 {
    crate::pi::read_raw_mmio_word(vaddr).expect("mapped device register")
}

fn mmio_write(vaddr: u64, value: u32) {
    assert!(
        crate::pi::write_raw_mmio_word(vaddr, value),
        "unmapped write {vaddr:#x}"
    );
}

/// `reads` consecutive raw `tx=1 rx=4 cmd=0x01` channels, then `0xFE`, with
/// the PIF-control byte set as a guest's DRAM-to-PIF block would.
fn raw_read_packet(reads: usize) -> [u8; 64] {
    let mut block = [0u8; 64];
    for channel in 0..reads {
        let at = channel * 7;
        block[at..at + 3].copy_from_slice(&[1, 4, 0x01]);
    }
    block[reads * 7] = 0xFE;
    block[63] = 1;
    block
}

fn read_logical_bytes(base: *mut u8, offset: u32, len: usize) -> Vec<u8> {
    // SAFETY: every caller passes the pointer of a live test allocation that
    // is at least `offset + len` bytes long.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(base) };
    (0..len)
        .map(|index| unsafe {
            storage.read_u8(RdramAddr::from_offset(
                offset + u32::try_from(index).unwrap(),
            ))
        })
        .collect()
}

fn start_raw_si_dram_to_pif(rdram: &mut [u8], dram_offset: u32) {
    let mut ctx = ctx_zeroed();
    ctx.r4 = 1;
    ctx.r5 = 0x8000_0000 | u64::from(dram_offset);
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
}

fn start_raw_si_pif_to_dram(rdram: &mut [u8], dram_offset: u32) {
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0;
    ctx.r5 = 0x8000_0000 | u64::from(dram_offset);
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
}

/// Write the frame at `dram_offset` to PIF RAM (which only parses it), then
/// start the read DMA that executes it; returns the read's deadline.
fn parse_then_start_raw_pif_read(rdram: &mut [u8], dram_offset: u32) -> u64 {
    start_raw_si_dram_to_pif(rdram, dram_offset);
    let write = crate::next_device_deadline().expect("SI write deadline");
    assert_eq!(
        crate::advance_virtual_time(write).controller_input_wait(),
        None,
        "a PIF write only parses its frame"
    );
    mmio_write(SI_STATUS, 0);
    start_raw_si_pif_to_dram(rdram, dram_offset);
    crate::next_device_deadline().expect("SI read deadline")
}

/// Queue an SP-to-RDRAM DMA of `len` DMEM bytes (from DMEM 0) to `dram`.
fn start_sp_dmem_to_rdram(dmem: &[u8], dram: u32) {
    for (index, word) in dmem.chunks(4).enumerate() {
        mmio_write(
            SP_DMEM + 4 * index as u64,
            u32::from_be_bytes(word.try_into().unwrap()),
        );
    }
    mmio_write(SP_MEM_ADDR, 0);
    mmio_write(SP_DRAM_ADDR, dram);
    mmio_write(SP_WR_LEN, u32::try_from(dmem.len() - 1).unwrap());
}

#[derive(Debug, PartialEq, Eq)]
struct HeldFingerprint {
    sim_time: u64,
    fabric_now: u64,
    next_deadline: Option<u64>,
    rdram: Vec<u8>,
    mi_interrupt: u32,
    sp_dma_busy: u32,
    si_busy: bool,
    poll_ordinal: Option<ControllerPollOrdinal>,
    wait: Option<ControllerInputWait>,
    held_target: Option<u64>,
    pif: [u8; 64],
}

fn held_fingerprint(base: *mut u8, len: usize) -> HeldFingerprint {
    HeldFingerprint {
        sim_time: crate::sim_time(),
        fabric_now: with_host(|host| host.device_fabric.now().get()),
        next_deadline: crate::next_device_deadline(),
        rdram: read_logical_bytes(base, 0, len),
        mi_interrupt: mmio_read(MI_INTERRUPT),
        sp_dma_busy: mmio_read(SP_DMA_BUSY),
        si_busy: with_host(|host| host.device_fabric.pending_si_request().is_some()),
        poll_ordinal: authoritative_controller_poll_ordinal(),
        wait: controller_input_wait(),
        held_target: held_controller_time_target(),
        pif: with_host(|host| *host.device_fabric.pif_ram()),
    }
}

fn two_port_session() -> (
    ControllerPortSet,
    InputIngress,
    AuthoritativeControllerInput,
) {
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2]);
    let (ingress, source) =
        bounded_input_loopback(SESSION, ports, NonZeroUsize::new(4).unwrap(), ordinal(0)).unwrap();
    let guard = AuthoritativeControllerInput::install(Box::new(source), SESSION, ports, ordinal(0))
        .unwrap();
    (ports, ingress, guard)
}

fn session_bundle(ports: ControllerPortSet, poll: u64) -> InputBundle {
    InputBundle::try_new(
        SESSION,
        ordinal(poll),
        ports.iter().map(|port| (port, scripted_input(poll, port))),
    )
    .unwrap()
}

/// Exact interleaving closed: an SP-to-RDRAM DMA ordered *before* the raw SI
/// write in the same cycle rewrites the 64-byte PIF packet from "read port 1"
/// to "read ports 1 and 2". The write must copy the rewritten bytes into PIF
/// RAM, so the read that executes the frame is admitted on both ports. Copying
/// the pre-cycle bytes would latch a one-port read set.
#[test]
fn netplay_same_cycle_sp_dma_rewriting_the_raw_si_packet_is_admitted_on_the_new_bytes() {
    reset();
    let (ports, ingress, _guard) = two_port_session();
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    let base = rdram.as_mut_ptr();
    unsafe { crate::register_process_rdram(base, rdram.len()) };
    write_logical_bytes(&mut rdram, 0, &raw_read_packet(1));

    // SP DMA first (lower event sequence), then SI with the same deadline.
    start_sp_dmem_to_rdram(&raw_read_packet(2), 0);
    let deadline = crate::next_device_deadline().expect("SP DMA deadline");
    with_host(|host| host.device_fabric.set_si_latency(Cycles::new(deadline)));
    start_raw_si_dram_to_pif(&mut rdram, 0);
    assert_eq!(crate::next_device_deadline(), Some(deadline));
    assert_eq!(
        shared_deadline_kinds(deadline),
        vec![
            fn64_runtime::ScheduledDeviceEventKind::SpDma,
            fn64_runtime::ScheduledDeviceEventKind::Si
        ],
        "the SP DMA must be ordered before the SI event at the shared deadline"
    );
    assert_eq!(mmio_read(SP_DMA_BUSY), 1);

    let wait = ControllerInputWait {
        ordinal: ordinal(0),
    };
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None,
        "a PIF write only parses its frame"
    );
    assert_eq!(mmio_read(SP_DMA_BUSY), 0, "the earlier event is committed");
    let mut parsed = raw_read_packet(2);
    parsed[63] = 0;
    assert_eq!(
        with_host(|host| *host.device_fabric.pif_ram()),
        parsed,
        "the write copied the bytes the earlier same-cycle SP DMA left"
    );
    mmio_write(SI_STATUS, 0);
    start_raw_si_pif_to_dram(&mut rdram, 0);
    let deadline = crate::next_device_deadline().expect("SI read deadline");
    let first = crate::advance_virtual_time(deadline);
    assert_eq!(first.controller_input_wait(), Some(wait));
    assert_eq!(
        mmio_read(MI_INTERRUPT) & MI_INTERRUPT_SI,
        0,
        "the SI event itself must not have fired"
    );
    assert!(with_host(|host| host
        .device_fabric
        .pending_si_request()
        .is_some()));
    assert_eq!(last_committed_controller_poll(), None);
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(0)));

    // Every further retry is a pure no-op across clocks, RDRAM, SI and MI.
    let held = held_fingerprint(base, rdram.len());
    for _ in 0..4 {
        let retry = crate::advance_virtual_time(deadline);
        assert_eq!(retry.controller_input_wait(), Some(wait));
        assert_eq!(held_fingerprint(base, rdram.len()), held);
    }

    ingress.try_submit(session_bundle(ports, 0)).unwrap();
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    let committed = last_committed_controller_poll().expect("the poll committed");
    assert_eq!(
        committed.ports_read, ports,
        "admission saw both rewritten ports"
    );
    assert_eq!(committed.at.get(), deadline);
    assert_ne!(mmio_read(MI_INTERRUPT) & MI_INTERRUPT_SI, 0);
    let pif = with_host(|host| *host.device_fabric.pif_ram());
    assert_eq!(
        &pif[3..7],
        &scripted_input(0, ControllerPort::PORT_1).read_data_response()
    );
    assert_eq!(
        &pif[10..14],
        &scripted_input(0, ControllerPort::PORT_2).read_data_response()
    );
}

/// Exact interleaving closed: an SP-to-RDRAM DMA is ordered before the SI
/// read in one cycle, so boundary pre-admission defers and the poll is gated
/// at the SI event's own turn: the SP DMA commits, the read holds with SI
/// busy and MI SI clear, and retries change nothing until the input arrives.
#[test]
fn netplay_same_cycle_sp_dma_before_a_raw_pif_read_holds_at_the_si_turn() {
    use fn64_runtime::{device::SpSignalWrite, RcpTaskCompletionPlan, ScheduledDeviceEventKind};
    const SET_SIG2: u32 = 1 << 14;
    const SIG2: u32 = 1 << 9;

    reset();
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let (ingress, source) =
        bounded_input_loopback(SESSION, ports, NonZeroUsize::new(2).unwrap(), ordinal(0)).unwrap();
    let _guard =
        AuthoritativeControllerInput::install(Box::new(source), SESSION, ports, ordinal(0))
            .unwrap();
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    let base = rdram.as_mut_ptr();
    unsafe { crate::register_process_rdram(base, rdram.len()) };
    write_logical_bytes(&mut rdram, 0, &raw_read_packet(1));
    start_raw_si_dram_to_pif(&mut rdram, 0);
    let write = crate::next_device_deadline().expect("SI write deadline");
    assert_eq!(crate::advance_virtual_time(write).controller_input_wait(), None);
    mmio_write(SI_STATUS, 0);

    start_sp_dmem_to_rdram(&[0xA5; 64], 0x80);
    let deadline = crate::next_device_deadline().expect("SP DMA deadline");
    let now = with_host(|host| host.device_fabric.now().get());
    with_host(|host| host.device_fabric.set_si_latency(Cycles::new(deadline - now)));
    start_raw_si_pif_to_dram(&mut rdram, 0);
    // SP DMA advances the fabric to the shared cycle. SI must then hold
    // the later signal in the queue until the controller input arrives.
    with_host(|host| {
        host.device_fabric
            .start_rcp_task_with_signals(
                RcpTaskCompletionPlan::SpOnly,
                Cycles::new(deadline - now + 1),
                &[SpSignalWrite {
                    offset: Cycles::new(deadline - now),
                    command: SET_SIG2,
                }],
            )
            .unwrap();
    });
    assert_eq!(
        shared_deadline_kinds(deadline),
        vec![
            ScheduledDeviceEventKind::SpDma,
            ScheduledDeviceEventKind::Si,
            ScheduledDeviceEventKind::SpSignal(SET_SIG2),
        ]
    );

    let wait = ControllerInputWait {
        ordinal: ordinal(0),
    };
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        Some(wait)
    );
    assert_eq!(mmio_read(SP_DMA_BUSY), 0, "the earlier SP DMA committed");
    assert_eq!(read_logical_bytes(base, 0x80, 4), vec![0xA5; 4]);
    assert_eq!(mmio_read(MI_INTERRUPT) & MI_INTERRUPT_SI, 0);
    assert!(with_host(|host| host.device_fabric.pending_si_request().is_some()));
    let snapshot = || with_host(|host| host.device_fabric.evidence_snapshot());
    let state = snapshot();
    assert_eq!(state.guest.now.get(), deadline);
    let [si, signal, completion] = state.scheduled_events.as_slice() else {
        panic!("expected held SI, pending signal and SP completion");
    };
    assert_eq!(si.kind, ScheduledDeviceEventKind::Si);
    assert_eq!(si.at, state.guest.now);
    assert_eq!(signal.kind, ScheduledDeviceEventKind::SpSignal(SET_SIG2));
    assert_eq!(signal.at, si.at);
    assert!(si.sequence < signal.sequence);
    assert_eq!(Some(signal.token), state.pending_sp_token);
    assert_eq!(completion.kind, ScheduledDeviceEventKind::Sp);
    assert_eq!(completion.token, signal.token);
    assert_eq!(completion.at.get(), deadline + 1);
    assert_eq!(state.guest.sp_status & SIG2, 0);
    let held = held_fingerprint(base, rdram.len());
    for _ in 0..4 {
        assert_eq!(
            crate::advance_virtual_time(deadline).controller_input_wait(),
            Some(wait)
        );
        assert_eq!(held_fingerprint(base, rdram.len()), held);
        assert_eq!(snapshot(), state);
    }

    ingress.try_submit(session_bundle(ports, 0)).unwrap();
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    let committed = last_committed_controller_poll().expect("the poll committed");
    assert_eq!(committed.at.get(), deadline);
    assert_ne!(mmio_read(MI_INTERRUPT) & MI_INTERRUPT_SI, 0);
    assert_eq!(
        read_logical_bytes(base, 3, 4),
        scripted_input(0, ControllerPort::PORT_1).read_data_response()
    );
    let released = snapshot();
    assert_eq!(released.scheduled_events, [*completion]);
    assert_eq!(released.guest.sp_status & SIG2, SIG2);
    // A CPU clear after delivery must survive another pump and BREAK.
    with_host(|host| host.device_fabric.write_sp_status(1 << 13));
    for at in [deadline, deadline + 1] {
        assert_eq!(crate::advance_virtual_time(at).controller_input_wait(), None);
        assert_eq!(snapshot().guest.sp_status & SIG2, 0);
    }
    assert_eq!(snapshot().pending_sp_token, None);
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(1)));
}

/// Cycles of a 64-byte SP DMA from device time 0 (8 RCP clocks of setup plus
/// 64/8 transfer clocks at 3:2); asserted against the scheduled events below.
const SP_DMA_64_BYTE_CYCLES: u64 = 24;

fn shared_deadline_kinds(deadline: u64) -> Vec<fn64_runtime::ScheduledDeviceEventKind> {
    let mut events = with_host(|host| host.device_fabric.evidence_snapshot().scheduled_events);
    events.sort_by_key(|event| (event.at, event.sequence));
    events
        .into_iter()
        .filter(|event| event.at.get() == deadline)
        .map(|event| event.kind)
        .collect()
}

/// The SI event is first at its deadline and an SP DMA completes after it in
/// the same cycle. With input missing, neither the SI completion nor the later
/// event may be visible through MI/SP registers; both commit, in event order,
/// once the input arrives. Retries leave every observable register untouched.
#[test]
fn netplay_shared_deadline_events_after_a_missing_si_poll_wait_with_mi_registers_unchanged() {
    reset();
    let (ports, ingress, _guard) = two_port_session();
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    let base = rdram.as_mut_ptr();
    unsafe { crate::register_process_rdram(base, rdram.len()) };
    write_logical_bytes(&mut rdram, 0, &raw_read_packet(2));

    with_host(|host| {
        host.device_fabric
            .set_si_latency(Cycles::new(SP_DMA_64_BYTE_CYCLES))
    });
    let deadline = parse_then_start_raw_pif_read(&mut rdram, 0);
    start_sp_dmem_to_rdram(&[0xAB; 64], 0x80);
    assert_eq!(deadline, 2 * SP_DMA_64_BYTE_CYCLES);
    assert_eq!(
        shared_deadline_kinds(deadline),
        vec![
            fn64_runtime::ScheduledDeviceEventKind::Si,
            fn64_runtime::ScheduledDeviceEventKind::SpDma
        ],
        "SI must be ordered first at the shared deadline"
    );
    assert_eq!(mmio_read(SP_DMA_BUSY), 1);

    let wait = ControllerInputWait {
        ordinal: ordinal(0),
    };
    let before = held_fingerprint(base, rdram.len());
    for attempt in 0..4 {
        let advance = crate::advance_virtual_time(deadline);
        assert_eq!(
            advance.controller_input_wait(),
            Some(wait),
            "attempt {attempt}"
        );
        assert_eq!(
            held_fingerprint(base, rdram.len()),
            HeldFingerprint {
                wait: Some(wait),
                held_target: Some(deadline),
                rdram: before.rdram.clone(),
                ..before
            },
            "attempt {attempt}: a missing SI poll moved state"
        );
        assert_eq!(mmio_read(MI_INTERRUPT) & MI_INTERRUPT_SI, 0);
        assert_eq!(mmio_read(SP_DMA_BUSY), 1, "the later event must wait too");
    }

    ingress.try_submit(session_bundle(ports, 0)).unwrap();
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    assert_ne!(mmio_read(MI_INTERRUPT) & MI_INTERRUPT_SI, 0);
    assert_eq!(mmio_read(SP_DMA_BUSY), 0);
    assert_eq!(read_logical_bytes(base, 0x80, 64), vec![0xAB; 64]);
    assert_eq!(held_controller_time_target(), None);
}

/// A shorter `advance_virtual_time` while input is missing must neither
/// resume the guest nor shorten or discard the remainder of the held target.
#[test]
fn netplay_shorter_advance_never_erases_a_held_time_target() {
    reset();
    let queue = register_si_queue();
    let (ingress, source) = bounded_input_loopback(
        SESSION,
        session_ports(),
        NonZeroUsize::new(4).unwrap(),
        ordinal(0),
    )
    .unwrap();
    let _guard = AuthoritativeControllerInput::install(
        Box::new(source),
        SESSION,
        session_ports(),
        ordinal(0),
    )
    .unwrap();
    initialize_controller_manager_for_test_channels(4);
    let guest_ran = Rc::new(Cell::new(false));
    let flag = Rc::clone(&guest_ran);
    spawn_test_thread(362, 10, move || flag.set(true));

    start_controller_poll(queue, ControllerPollKind::Read, 4).unwrap();
    let deadline = crate::next_device_deadline().unwrap();
    let target = deadline + 1_000;
    let wait = ControllerInputWait {
        ordinal: ordinal(0),
    };
    assert_eq!(
        crate::advance_virtual_time(target).controller_input_wait(),
        Some(wait)
    );
    assert_eq!(held_controller_time_target(), Some(target));
    let frozen = (
        crate::sim_time(),
        with_host(|host| host.device_fabric.now().get()),
    );

    // A shorter or no-op advance keeps the wait and the full target.
    for shorter in [crate::sim_time(), deadline] {
        assert_eq!(
            crate::advance_virtual_time(shorter).controller_input_wait(),
            Some(wait),
            "advance to {shorter} while missing"
        );
        assert_eq!(
            held_controller_time_target(),
            Some(target),
            "advance to {shorter}"
        );
        assert!(
            !crate::run_one_step(),
            "no guest may run while input is missing"
        );
        assert!(!guest_ran.get());
        assert_eq!(held_controller_time_target(), Some(target));
        assert_eq!(
            (
                crate::sim_time(),
                with_host(|host| host.device_fabric.now().get())
            ),
            frozen
        );
    }

    // Input arrives; the SI deadline itself commits without losing the rest.
    ingress.try_submit(scripted_bundle(0)).unwrap();
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    assert_eq!(crate::sim_time(), deadline);
    assert_eq!(held_controller_time_target(), Some(target));
    assert_eq!(
        crate::simulation_state_digest(),
        Err(crate::SimulationStateDigestError::UncommittedBoundary)
    );
    assert!(
        !guest_ran.get(),
        "the guest still may not run before the held target"
    );
    assert!(crate::run_one_step());
    assert!(guest_ran.get());
    assert!(crate::sim_time() >= target);
    assert_eq!(held_controller_time_target(), None);
    drain_si_completion(queue);
}

#[test]
fn netplay_pif_rx_format_end_admits_only_the_preceding_read() {
    reset();
    let (ports, ingress, _guard) = two_port_session();
    ingress.try_submit(session_bundle(ports, 0)).unwrap();

    let mut block = raw_read_packet(1);
    block[7..9].copy_from_slice(&[0x01, 0xFE]);
    block[9..16].copy_from_slice(&raw_read_packet(1)[..7]);
    block[16] = 0xFE;
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    write_logical_bytes(&mut rdram, 0, &block);
    let deadline = parse_then_start_raw_pif_read(&mut rdram, 0);

    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    let committed = last_committed_controller_poll().expect("the poll committed");
    assert_eq!(
        committed.ports_read,
        ControllerPortSet::from_ports([ControllerPort::PORT_1])
    );
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(1)));
    let pif = with_host(|host| *host.device_fabric.pif_ram());
    assert_eq!(
        &pif[3..7],
        &scripted_input(0, ControllerPort::PORT_1).read_data_response()
    );
    assert_eq!(&pif[7..17], &block[7..17]);
}

#[test]
fn netplay_pif_preflight_continues_after_tx_channel_reset() {
    let mut block = raw_read_packet(1);
    block.copy_within(..8, 1);
    block[0] = 0xFD;

    let reads = standard_controller_read_ports(&block, |port| {
        assert_eq!(port, 1);
        fn64_runtime::PortState::StandardControllerNoPak
    });
    assert_eq!(
        reads,
        ControllerPortSet::from_ports([ControllerPort::PORT_2])
    );
}

/// A malformed `0x01` command (here `tx=1 rx=3`) is not a controller read: the
/// preflight neither consumes a bundle nor reports `Missing`, and execution
/// flags the channel without ever touching the source.
#[test]
fn netplay_malformed_controller_read_shape_completes_without_consulting_the_source() {
    struct CountingSource(Rc<Cell<u32>>);
    impl ControllerInputSource for CountingSource {
        fn take_for_poll(&mut self, _: InputPollRequest) -> Result<InputBundle, InputSourceError> {
            self.0.set(self.0.get() + 1);
            Err(InputSourceError::Missing {
                ordinal: ordinal(0),
            })
        }
    }
    reset();
    let consulted = Rc::new(Cell::new(0));
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let _guard = AuthoritativeControllerInput::install(
        Box::new(CountingSource(Rc::clone(&consulted))),
        SESSION,
        ports,
        ordinal(0),
    )
    .unwrap();
    let mut block = [0u8; 64];
    block[..3].copy_from_slice(&[1, 3, 0x01]);
    block[3 + 3] = 0xFE;
    block[63] = 1;
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    let base = rdram.as_mut_ptr();
    unsafe { crate::register_process_rdram(base, rdram.len()) };
    write_logical_bytes(&mut rdram, 0, &block);
    let deadline = parse_then_start_raw_pif_read(&mut rdram, 0);

    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    let pif = with_host(|host| *host.device_fabric.pif_ram());
    assert_eq!(&pif[..7], &[1, 0x43, 0x01, 0, 0, 0, 0xFE]);
    assert_eq!(consulted.get(), 0, "the source must not be consulted");
    assert_eq!(controller_input_wait(), None);
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(0)));
}

/// A malformed channel preceding a valid `1/4` read is flagged without being
/// admitted as a read, and does not hide the later one: preflight and
/// execution must agree on the exact port set the poll consumes.
#[test]
fn netplay_malformed_channel_before_valid_read_admits_only_the_valid_read() {
    reset();
    let (ports, ingress, _guard) = two_port_session();
    ingress.try_submit(session_bundle(ports, 0)).unwrap();

    let mut block = [0u8; 64];
    // Port 0: malformed `0x01` (tx=1, rx=3 -> 6 bytes).
    block[0..3].copy_from_slice(&[1, 3, 0x01]);
    // Port 1: valid `0x01` (tx=1, rx=4 -> 7 bytes).
    block[6..9].copy_from_slice(&[1, 4, 0x01]);
    block[13] = 0xFE;
    block[63] = 1;
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    write_logical_bytes(&mut rdram, 0, &block);
    let deadline = parse_then_start_raw_pif_read(&mut rdram, 0);

    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    let committed = last_committed_controller_poll().expect("the poll committed");
    assert_eq!(
        committed.ports_read,
        ControllerPortSet::from_ports([ControllerPort::PORT_2])
    );
    assert_eq!(authoritative_controller_poll_ordinal(), Some(ordinal(1)));
    let pif = with_host(|host| *host.device_fabric.pif_ram());
    assert_eq!(&pif[..6], &[1, 0x43, 0x01, 0, 0, 0]);
    assert_eq!(
        &pif[9..13],
        &scripted_input(0, ControllerPort::PORT_2).read_data_response()
    );
}

mod lockstep {
    use super::*;
    use crate::{simulation_state_digest, SimulationStateDigestError};
    use fn64_runtime::{
        DesyncReport, InputDelay, LockstepDesyncError, LockstepPollDigest, LockstepSessionConfig,
        LockstepSessionError, LoopbackLockstepSession, SimulationStateDigest,
    };
    use std::sync::mpsc::{channel, Receiver, Sender};

    fn physical_rdram() -> Vec<u8> {
        vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE]
    }

    fn register_rdram(rdram: &mut [u8]) {
        // SAFETY: each fixture retains the allocation until its last guest or
        // device operation completes and resets the runtime before releasing it.
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    }

    fn install_digest_gate(first: u64) -> (InputIngress, AuthoritativeControllerInput) {
        let ports = session_ports();
        let (ingress, source) = bounded_input_loopback(
            SESSION,
            ports,
            NonZeroUsize::new(8).unwrap(),
            ordinal(first),
        )
        .unwrap();
        let gate =
            AuthoritativeControllerInput::install(Box::new(source), SESSION, ports, ordinal(first))
                .unwrap();
        (ingress, gate)
    }

    /// Audio tasks run in slices that can span a controller poll, so peers
    /// must be able to compare one that has not reached BREAK.
    #[test]
    fn simulation_state_digest_covers_a_paced_audio_task() {
        const SP_STATUS: u64 = 0xFFFF_FFFF_A404_0010;
        let digest = || {
            reset();
            crate::load_rom(vec![0; 64]);
            let mut rdram = physical_rdram();
            register_rdram(&mut rdram);
            let (_ingress, _gate) = install_digest_gate(0);
            with_host(|host| {
                let memory = host.device_fabric.rsp_memory_mut();
                let at = |bank, offset| fn64_runtime::RspMemAddr::from_parts(bank, offset);
                for (index, word) in [0x1000_ffffu32, 0x2442_0001].into_iter().enumerate() {
                    memory
                        .write_bytes(
                            at(fn64_runtime::RspMemoryBank::Imem, index as u16 * 4),
                            &word.to_be_bytes(),
                        )
                        .unwrap();
                }
                memory
                    .write_bytes(
                        at(
                            fn64_runtime::RspMemoryBank::Dmem,
                            fn64_runtime::OS_TASK_DMEM_OFFSET as u16,
                        ),
                        &fn64_runtime::M_AUDTASK.to_be_bytes(),
                    )
                    .unwrap();
            });
            crate::pi::set_live_sp_pc(0);
            assert!(crate::pi::write_live_device_mmio(SP_STATUS, 1));
            assert!(crate::task_dispatch::lle_poll_pending());
            let digest = simulation_state_digest().expect("a paced task is comparable");
            crate::task_dispatch::abandon_lle_poll();
            reset();
            digest
        };
        assert_eq!(digest(), digest());
    }

    /// The same for an RSP that counts passes until the CPU signals (#1160). Peers
    /// differ if one has counted further.
    #[cfg(feature = "recomp-rs")]
    #[test]
    fn simulation_state_digest_covers_a_counted_wait() {
        use fn64_cpu_runtime::cpi::{set_issue_timing, TransferPolicy};
        // Load the passes to wait for from DMEM, then wait for signal 1.
        const WAIT: [u32; 9] = [
            0x8c11_0000,
            0x4010_2000,
            0x3210_0100,
            0x1600_0004,
            0,
            0x2631_ffff,
            0x1e20_fffa,
            0,
            0x0000_000d,
        ];
        fn write(bank: fn64_runtime::RspMemoryBank, words: &[u32]) {
            let bytes: Vec<u8> = words.iter().copied().flat_map(u32::to_be_bytes).collect();
            let at = fn64_runtime::RspMemAddr::from_parts(bank, 0);
            let write = |host: &mut crate::HostState| {
                host.device_fabric.rsp_memory_mut().write_bytes(at, &bytes)
            };
            with_host(write).unwrap();
        }
        let digest = |clock: Option<TransferPolicy>, passes: u32| {
            use fn64_runtime::RspMemoryBank::{Dmem, Imem};
            reset();
            crate::load_rom(vec![0; 64]);
            set_issue_timing(clock);
            let mut rdram = physical_rdram();
            register_rdram(&mut rdram);
            let (_ingress, _gate) = install_digest_gate(0);
            write(Imem, &WAIT);
            write(Dmem, &[passes]);
            crate::pi::set_live_sp_pc(0);
            assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A404_0010, 1));
            assert!(crate::task_dispatch::lle_poll_pending());
            // From here on only the counter tells the peers apart.
            write(Dmem, &[0]);
            let digest = simulation_state_digest().expect("a counted wait is comparable");
            crate::task_dispatch::abandon_lle_poll();
            set_issue_timing(None);
            reset();
            digest
        };
        for clock in [None, Some(TransferPolicy::Carry)] {
            assert_eq!(digest(clock, 9_000), digest(clock, 9_000));
            assert_ne!(digest(clock, 9_000), digest(clock, 30_000));
        }
    }

    /// A polling RSP wait (`RspWait::Poll(_)`) commits its memory, registers,
    /// and DPC submissions before yielding to the CPU, so a controller poll
    /// during any poll wait (`Signal`, `ReadDma`, `FrozenDpc`) must produce a
    /// deterministic, bit-identical digest across independent peers while
    /// still distinguishing poll kinds/registers and rejecting unquiesced
    /// `InFlight` phases without a suspended snapshot (#1264).
    #[test]
    fn simulation_state_digest_covers_a_polling_rsp_wait() {
        const SP_STATUS: u64 = 0xFFFF_FFFF_A404_0010;
        const DPC_STATUS: u64 = 0xFFFF_FFFF_A410_000C;
        const DPC_SET_FREEZE: u32 = 1 << 3;

        // Prefix `ori r3, r0, imm` lets us perturb only an RSP GPR while
        // keeping the loop shape and DMEM/RDRAM identical.
        let signal_loop = |tag: u16| {
            [
                0x3403_0000 | u32::from(tag), // ori r3, r0, tag
                0x4002_2000,                  // mfc0 r2, SP_STATUS
                0x1000_fffe,                  // beq r0, r0, -2 (back to mfc0)
                0x0000_0000,                  // nop
            ]
        };
        let read_dma_loop = |tag: u16| {
            [
                0x3403_0000 | u32::from(tag), // ori r3, r0, tag
                0x4080_0000,                  // mtc0 r0, SP_MEM_ADDR
                0x4080_0800,                  // mtc0 r0, SP_DRAM_ADDR
                0x4080_1000,                  // mtc0 r0, SP_RD_LEN (8 bytes)
                0x1000_fffc,                  // beq r0, r0, -4 (back to mtc0 SP_MEM_ADDR)
                0x0000_0000,                  // nop
            ]
        };
        let frozen_dpc_loop = |tag: u16| {
            [
                0x3403_0000 | u32::from(tag), // ori r3, r0, tag
                0x4002_5800,                  // mfc0 r2, DPC_STATUS
                0x1000_fffe,                  // beq r0, r0, -2 (back to mfc0)
                0x0000_0000,                  // nop
            ]
        };

        let digest_for = |words: &[u32], freeze_dpc: bool, expected_poll: fn64_audio::rsp::interpreter::RspPoll| {
            reset();
            crate::load_rom(vec![0; 64]);
            let mut rdram = physical_rdram();
            register_rdram(&mut rdram);
            let (_ingress, _gate) = install_digest_gate(0);
            if freeze_dpc {
                assert!(crate::pi::write_live_device_mmio(DPC_STATUS, DPC_SET_FREEZE));
            }
            with_host(|host| {
                let bytes: Vec<u8> = words.iter().copied().flat_map(u32::to_be_bytes).collect();
                let at = fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0);
                host.device_fabric
                    .rsp_memory_mut()
                    .write_bytes(at, &bytes)
                    .unwrap();
            });
            crate::pi::set_live_sp_pc(0);
            // Clear SP_HALT via raw MMIO kick to enter the poll loop.
            assert!(crate::pi::write_live_device_mmio(SP_STATUS, 1));
            assert!(crate::task_dispatch::lle_poll_pending());
            let wait_kind = crate::task_dispatch::with_suspended_rsp(|_, wait, _, _| wait)
                .expect("suspended polling task must be observable");
            assert_eq!(
                wait_kind,
                crate::task_dispatch::SuspendedRspWait::Poll(expected_poll)
            );
            let digest = simulation_state_digest()
                .expect("a controller poll during RspWait::Poll must produce a valid digest");
            crate::task_dispatch::abandon_lle_poll();
            reset();
            digest
        };

        use fn64_audio::rsp::interpreter::RspPoll;
        let sig_a = digest_for(&signal_loop(1), false, RspPoll::Signal);
        let sig_b = digest_for(&signal_loop(1), false, RspPoll::Signal);
        let sig_perturbed = digest_for(&signal_loop(2), false, RspPoll::Signal);
        assert_eq!(sig_a, sig_b, "two peers in RspPoll::Signal must match");
        assert_ne!(
            sig_a, sig_perturbed,
            "perturbing an RSP register in RspPoll::Signal must change the digest"
        );

        let dma_a = digest_for(&read_dma_loop(1), false, RspPoll::ReadDma);
        let dma_b = digest_for(&read_dma_loop(1), false, RspPoll::ReadDma);
        assert_eq!(dma_a, dma_b, "two peers in RspPoll::ReadDma must match");
        assert_ne!(sig_a, dma_a, "Signal and ReadDma waits must differ");

        let dpc_a = digest_for(&frozen_dpc_loop(1), true, RspPoll::FrozenDpc);
        let dpc_b = digest_for(&frozen_dpc_loop(1), true, RspPoll::FrozenDpc);
        assert_eq!(dpc_a, dpc_b, "two peers in RspPoll::FrozenDpc must match");
        assert_ne!(sig_a, dpc_a, "Signal and FrozenDpc waits must differ");

        // An unquiesced InFlight phase without a suspended PollingTask must
        // still trap loudly with `RspInFlight`.
        reset();
        crate::load_rom(vec![0; 64]);
        let mut rdram = physical_rdram();
        register_rdram(&mut rdram);
        let (_ingress, _gate) = install_digest_gate(0);
        with_host(|host| {
            let admission_generation = host.next_rsp_task_admission_generation.advance();
            host.rsp_interpreter_state =
                crate::task_dispatch::RspInterpreterStateEvidenceSnapshot::InFlight {
                    owner: crate::task_dispatch::RspInterpreterOwner::RawKick {
                        admission_generation,
                    },
                };
        });
        assert_eq!(
            simulation_state_digest(),
            Err(SimulationStateDigestError::RspInFlight)
        );
        reset();
    }

    #[test]
    fn simulation_state_digest_perturbation_matrix() {
        use fn64_runtime::{ControllerPak, Cycles, InMemorySaveStorage, InterruptSource, SaveType};
        type Perturbation = (&'static str, fn(&mut [u8]));

        let cases: &[Perturbation] = &[
            ("RDRAM", |rdram| rdram[0x100] ^= 1),
            ("PIF RAM", |_| {
                with_host(|host| host.device_fabric.pif_ram_cpu_write_w(0, 1).unwrap())
            }),
            ("MI interrupt", |_| {
                with_host(|host| host.device_fabric.raise_interrupt(InterruptSource::Si))
            }),
            ("MI mask", |_| {
                with_host(|host| {
                    host.device_fabric
                        .set_interrupt_mask(InterruptSource::Si, true)
                })
            }),
            ("VI origin", |_| mmio_write(0xA440_0004, 8)),
            ("PI DRAM address", |_| mmio_write(0xA460_0000, 8)),
            ("SI DRAM address", |_| mmio_write(0xA480_0000, 8)),
            ("AI bit rate", |_| mmio_write(0xA450_0014, 1)),
            ("AI hardware carry latch", |_| {
                crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
                mmio_write(0xA450_0010, 0x08a4);
                mmio_write(0xA450_0008, 1);
                mmio_write(0xA450_0000, 0x1000);
                mmio_write(0xA450_0004, 0x1000);
            }),
            ("HostKernel AI hdwrBugFlag", |_| {
                with_host(|host| host.ai_next_buffer_bug_flag = true);
            }),
            ("SP memory address", |_| mmio_write(0xA404_0000, 8)),
            ("DPC start address", |_| mmio_write(0xA410_0000, 8)),
            ("Flash identity", |_| {
                let mut identity = crate::flash_evidence_snapshot().identity;
                identity.flash_maker ^= 1;
                crate::set_flash_identity(identity);
            }),
            ("Controller Pak block", |_| {
                with_executor(|exec| {
                    let pak = exec.controller_pak_mut(0).unwrap();
                    let mut block = [0; 32];
                    pak.raw_read_block(0x1000, &mut block).unwrap();
                    block[0] ^= 1;
                    pak.raw_write_block(0x1000, &block).unwrap();
                })
            }),
            ("controller presence", |_| {
                with_executor(|exec| {
                    exec.set_controller_port_state(
                        3,
                        fn64_runtime::PortState::StandardControllerNoPak,
                    );
                })
            }),
            ("EEPROM save bytes", |_| {
                with_host(|host| {
                    let pi = host.device_fabric.pi_dma_mut();
                    let mut block = pi.eeprom_read_block(Cycles::ZERO, 0).unwrap();
                    block[0] ^= 1;
                    let deadline = pi.start_eeprom_write(Cycles::ZERO, 0, block).unwrap();
                    pi.advance_eeprom_to(deadline);
                })
            }),
            ("virtual time", |_| {
                assert_eq!(crate::advance_virtual_time(1).controller_input_wait(), None);
            }),
            ("timer wheel", |_| {
                with_executor(|exec| {
                    exec.set_timer(100, 0, RdramAddr::from_offset(QUEUE), 1, 0);
                })
            }),
            ("message queue", |_| {
                with_executor(|exec| {
                    assert_eq!(
                        exec.send_mesg(0, RdramAddr::from_offset(QUEUE), 1, false),
                        fn64_runtime::SendMesgOutcome::Delivered,
                    );
                })
            }),
            ("fpc_csr", |_| {
                let mut ctx = crate::RecompContext::zeroed();
                ctx.r4 = u64::from(crate::system::FPCSR_FS);
                // SAFETY: `__osSetFpcCsr_recomp` only updates thread-local `FPC_CSR` and `ctx.r2`.
                unsafe { crate::system::__osSetFpcCsr_recomp(std::ptr::null_mut(), &mut ctx) };
            }),
        ];

        let mut rdram = physical_rdram();
        for (family, perturb) in cases {
            reset();
            rdram.fill(0);
            register_rdram(&mut rdram);
            crate::load_rom(vec![0; 64]);
            crate::set_save(Box::new(InMemorySaveStorage::for_device(
                SaveType::Eeprom4k,
            )));
            with_executor(|exec| exec.attach_controller_pak(0, ControllerPak::new()));
            register_si_queue();
            let (_ingress, gate) = install_digest_gate(0);
            let before = simulation_state_digest().unwrap();
            perturb(&mut rdram);
            assert_ne!(before, simulation_state_digest().unwrap(), "{family}");
            drop(gate);
        }
        reset();
    }

    /// Same pending latches and length, different completed transfer.
    fn rsp_state_after_dma_at(mem: u32, dram: u32) -> fn64_audio::rsp::runtime::RspArchitecturalState {
        let mut rdram = vec![0; 0x1000];
        let mut machine = fn64_audio::rsp::runtime::RspMachine::new(&mut rdram);
        for (reg, value) in [(0, mem), (1, dram), (2, 7), (0, 0x40), (1, 0x400)] {
            assert_eq!(machine.write_cp0(reg, value), None);
        }
        machine.snapshot_architectural_state()
    }

    #[test]
    fn simulation_state_digest_binds_completed_rsp_dma_addresses() {
        let mut rdram = physical_rdram();
        reset();
        register_rdram(&mut rdram);
        crate::load_rom(vec![0; 64]);
        let (_ingress, gate) = install_digest_gate(0);
        let digest = |mem, dram| {
            let state = rsp_state_after_dma_at(mem, dram);
            assert_eq!((state.dma_mem_address(), state.dma_dram_address()), (0x40, 0x400));
            with_host(|host| {
                host.rsp_interpreter_state =
                    crate::RspInterpreterStateEvidenceSnapshot::Exact(state);
            });
            simulation_state_digest().unwrap()
        };
        let base = digest(0x100, 0x200);
        assert_eq!(base, digest(0x100, 0x200));
        assert_ne!(base, digest(0x108, 0x200), "SP_MEM_ADDR readback");
        assert_ne!(base, digest(0x100, 0x208), "SP_DRAM_ADDR readback");
        drop(gate);
        reset();
    }

    #[test]
    fn simulation_state_digest_isolates_ai_dma_address_carry() {
        let mut rdram = physical_rdram();
        let sample = |rdram: &mut [u8], dma_addr: u32| {
            reset();
            rdram.fill(0);
            register_rdram(rdram);
            crate::load_rom(vec![0; 64]);
            crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
            mmio_write(0xA450_0010, 0x08a4);
            mmio_write(0xA450_0008, 1);
            mmio_write(0xA450_0000, dma_addr);
            mmio_write(0xA450_0004, 0x1000);
            let deadline = crate::next_device_deadline().unwrap();
            assert_eq!(
                crate::advance_virtual_time(deadline).controller_input_wait(),
                None
            );
            // Clear MI_INTR_AI and normalize AI_DRAM_ADDR so every field in
            // DeviceEvidenceSnapshot, AbiHostEvidenceSnapshot, and
            // ExecutorControlEvidenceSnapshot matches except `ai_dma_address_carry`.
            mmio_write(0xA450_000C, 0);
            mmio_write(0xA450_0000, 0x1000);
            let (_ingress, gate) = install_digest_gate(0);
            let device = with_host(|host| host.device_fabric.evidence_snapshot());
            let host = crate::host_evidence_snapshot();
            let executor = with_executor(|exec| exec.control_evidence_snapshot());
            let digest = simulation_state_digest().unwrap();
            drop(gate);
            (device, host, executor, digest)
        };

        // 0x1000 + 0x1000 = 0x2000 (exact 8 KiB boundary -> carry = true)
        let (device_carry, host_carry, exec_carry, digest_carry) = sample(&mut rdram, 0x1000);
        // 0x1008 + 0x1000 = 0x2008 (non-boundary -> carry = false)
        let (device_plain, host_plain, exec_plain, digest_plain) = sample(&mut rdram, 0x1008);

        assert!(device_carry.ai_dma_address_carry);
        assert!(!device_plain.ai_dma_address_carry);
        let mut device_plain_flipped = device_plain.clone();
        device_plain_flipped.ai_dma_address_carry = true;
        assert_eq!(
            device_carry, device_plain_flipped,
            "every DeviceEvidenceSnapshot field other than ai_dma_address_carry must be identical"
        );
        assert_eq!(host_carry, host_plain);
        assert_eq!(exec_carry, exec_plain);
        assert_ne!(
            digest_carry, digest_plain,
            "flipping only ai_dma_address_carry must change simulation_state_digest"
        );
        reset();
    }

    /// A cartridge of zeroes hides from memory which blocks have landed, and the
    /// second block of one transfer is due when the first of a later one is.
    #[test]
    fn simulation_state_digest_binds_how_far_a_pi_transfer_has_got() {
        let mut rdram = physical_rdram();
        let sample = |rdram: &mut [u8], started_at: u64| {
            reset();
            rdram.fill(0);
            register_rdram(rdram);
            crate::load_rom(vec![0; 0x1000]);
            crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
            for (register, value) in [(0x14, 0x40), (0x18, 0x12), (0x1c, 7), (0x20, 3)] {
                mmio_write(0xA460_0000 + register, value);
            }
            crate::advance_virtual_time(started_at);
            mmio_write(0xA460_0000, 0x5c0);
            mmio_write(0xA460_0004, 0x1000_0040);
            mmio_write(0xA460_000C, 399);
            crate::advance_virtual_time(3_000);
            let (_ingress, gate) = install_digest_gate(0);
            let device = with_host(|host| host.device_fabric.evidence_snapshot());
            let digest = simulation_state_digest().unwrap();
            drop(gate);
            (device, digest)
        };
        let (early, early_digest) = sample(&mut rdram, 0);
        let (mut late, late_digest) = sample(&mut rdram, 4_919 - 2_369);
        let blocks = |device: &fn64_runtime::DeviceEvidenceSnapshot| device.pending_pi.unwrap().blocks;
        assert_eq!(blocks(&early).unwrap().landed, 128);
        assert_eq!(blocks(&late).unwrap().landed, 0);
        late.pending_pi.as_mut().unwrap().blocks = blocks(&early);
        assert_eq!(early, late, "nothing else tells the two apart");
        assert_ne!(early_digest, late_digest);
        reset();
    }

    #[test]
    fn simulation_state_digest_binds_poll_ordinal_but_excludes_live_input_and_host_addresses() {
        let mut first = physical_rdram();
        let mut second = physical_rdram();
        assert_ne!(first.as_ptr(), second.as_ptr());
        first[0x100] = 0x80;
        second.copy_from_slice(&first);

        let sample = |rdram: &mut [u8], poll, noise| {
            reset();
            register_rdram(rdram);
            let (_ingress, gate) = install_digest_gate(poll);
            set_controller_state(0, noise, 100, -100);
            let digest = simulation_state_digest().unwrap();
            set_controller_state(0, !noise, -100, 100);
            crate::set_trace_enabled(true);
            crate::set_device_trace_enabled(true);
            assert_eq!(digest, simulation_state_digest().unwrap());
            drop(gate);
            reset();
            digest
        };
        let baseline = sample(&mut first, 0, 0x5555);
        assert_eq!(baseline, sample(&mut second, 0, 0xAAAA));
        assert_ne!(baseline, sample(&mut second, 1, 0xAAAA));
    }

    #[test]
    fn simulation_state_digest_distinguishes_stopped_thread_suspended_waits() {
        let mut rdram = physical_rdram();
        let queue_a = RdramAddr::from_offset(0x400);
        let queue_b = RdramAddr::from_offset(0x440);
        let digest_for_wait = |rdram: &mut [u8], block_on: Option<RdramAddr>| {
            reset();
            rdram.fill(0);
            register_rdram(rdram);
            crate::load_rom(vec![0; 64]);
            crate::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
                fn64_runtime::SaveType::Eeprom4k,
            )));
            register_si_queue();
            with_executor(|exec| {
                exec.create_mesg_queue(queue_a, 1);
                exec.create_mesg_queue(queue_b, 1);
                exec.create_thread(1, 10, move |yielder, _resume| {
                    if let Some(mq_addr) = block_on {
                        yielder.suspend(fn64_runtime::Yield::BlockOnRecv {
                            mq_addr,
                            may_block: true,
                        });
                    } else {
                        yielder.suspend(fn64_runtime::Yield::PauseSelf);
                    }
                });
                exec.start_thread(1);
                assert!(exec.run_one_step());
                exec.stop_thread(1);
            });
            let (_ingress, gate) = install_digest_gate(0);
            let digest = simulation_state_digest().unwrap();
            drop(gate);
            digest
        };
        let paused = digest_for_wait(&mut rdram, None);
        let wait_a = digest_for_wait(&mut rdram, Some(queue_a));
        let wait_b = digest_for_wait(&mut rdram, Some(queue_b));
        assert_ne!(paused, wait_a, "suspended recv wait must perturb digest");
        assert_ne!(
            wait_a, wait_b,
            "different suspended wait queues must perturb digest"
        );
        reset();
    }

    #[test]
    fn simulation_state_digest_rejects_unregistered_waiting_and_poisoned_states() {
        use SimulationStateDigestError::*;
        reset();
        assert_eq!(simulation_state_digest(), Err(NoAuthoritativeInput));
        let (ingress, gate) = install_digest_gate(0);
        assert_eq!(simulation_state_digest(), Err(NoRdram));
        let mut rdram = physical_rdram();
        register_rdram(&mut rdram);
        let queue = register_si_queue();
        initialize_controller_manager_for_test_channels(4);
        start_controller_poll(queue, ControllerPollKind::Read, 4).unwrap();
        let deadline = crate::next_device_deadline().unwrap();
        let wait = ControllerInputWait {
            ordinal: ordinal(0),
        };
        for _ in 0..2 {
            assert_eq!(
                crate::advance_virtual_time(deadline).controller_input_wait(),
                Some(wait)
            );
            assert_eq!(simulation_state_digest(), Err(Waiting(wait)));
        }

        let wrong_session = NetplaySessionId::from_bytes([0xAB; 16]);
        let wrong_bundle =
            InputBundle::try_new(wrong_session, ordinal(0), scripted_bundle(0).inputs()).unwrap();
        ingress.try_submit(wrong_bundle).unwrap();
        assert!(catch_unwind(AssertUnwindSafe(|| crate::advance_virtual_time(deadline))).is_err());
        let failure =
            InputSourceError::IngressRejected(fn64_runtime::BrokerSubmitError::WrongSession {
                expected: SESSION,
                found: wrong_session,
            });
        assert_eq!(authoritative_controller_input_failure(), Some(failure));
        assert_eq!(simulation_state_digest(), Err(InputFailed(failure)));
        drop(gate);
        reset();
    }

    #[test]
    fn simulation_state_digest_binds_pending_sp_signal_order_and_deadlines() {
        use fn64_runtime::{device::SpSignalWrite, Cycles, RcpTaskCompletionPlan};
        let sample = |commands: [u32; 2], at| {
            reset();
            let mut rdram = physical_rdram();
            register_rdram(&mut rdram);
            let (_ingress, gate) = install_digest_gate(0);
            with_host(|host| {
                host.device_fabric
                    .start_rcp_task_with_signals(
                        RcpTaskCompletionPlan::SpOnly,
                        Cycles::new(9),
                        &commands.map(|command| SpSignalWrite {
                            offset: Cycles::new(at),
                            command,
                        }),
                    )
                    .unwrap();
            });
            let digest = simulation_state_digest().unwrap();
            drop(gate);
            reset();
            digest
        };
        let pair = [fn64_runtime::SP_SET_YIELD, fn64_runtime::SP_CLR_YIELD];
        let first = sample(pair, 4);
        assert_eq!(first, sample(pair, 4));
        assert_ne!(first, sample(pair, 5));
        assert_ne!(first, sample([pair[1], pair[0]], 4));
    }

    #[test]
    fn simulation_state_digest_binds_pending_deadlines_and_rejects_uncommitted_dpc() {
        use fn64_runtime::{Cycles, DpcSubmissionSource};

        let sample = |cycles| {
            reset();
            let mut rdram = physical_rdram();
            register_rdram(&mut rdram);
            let (_ingress, gate) = install_digest_gate(0);
            with_host(|host| {
                host.device_fabric
                    .start_dp_full_sync(Cycles::new(cycles))
                    .unwrap();
            });
            let digest = simulation_state_digest().unwrap();
            let token = with_host(|host| {
                host.device_fabric
                    .request_dpc_submission(DpcSubmissionSource::Rdram, 0x100, 0x108)
                    .unwrap()
                    .unwrap()
                    .token
            });
            assert_eq!(
                simulation_state_digest(),
                Err(SimulationStateDigestError::RendererInFlight)
            );
            with_host(|host| host.device_fabric.cancel_dpc_submission(token).unwrap());
            drop(gate);
            reset();
            digest
        };
        assert_ne!(sample(4), sample(5));
    }

    #[derive(Debug)]
    struct PeerTrace {
        polls: Vec<SimulationStateDigest>,
        end: Option<SimulationStateDigest>,
        waits: u32,
        desync: Option<DesyncReport>,
    }

    fn run_peer(
        late: bool,
        flip_rdram_at: Option<u64>,
        send_input: Sender<InputBundle>,
        receive_input: Receiver<InputBundle>,
        send_digest: Sender<LockstepPollDigest>,
        receive_digest: Receiver<LockstepPollDigest>,
    ) -> PeerTrace {
        reset();
        let mut rdram = physical_rdram();
        register_rdram(&mut rdram);
        let queue = register_si_queue();
        let config = LockstepSessionConfig {
            session: SESSION,
            ports: session_ports(),
            delay: InputDelay::new(2),
            capacity: NonZeroUsize::new(8).unwrap(),
        };
        let (mut session, source) =
            LoopbackLockstepSession::start(config, &[scripted_bundle(0), scripted_bundle(1)])
                .unwrap();
        let gate = AuthoritativeControllerInput::install(
            Box::new(source),
            config.session,
            config.ports,
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();

        let mut trace = PeerTrace {
            polls: Vec::new(),
            end: None,
            waits: 0,
            desync: None,
        };
        let mut waiting_delivery = std::collections::BTreeMap::new();
        for (index, plan) in PLANS.iter().enumerate() {
            let poll = index as u64;
            let captured = session
                .capture_local_input(
                    ordinal(poll),
                    scripted_bundle(poll + config.delay.polls()).inputs(),
                )
                .unwrap();
            assert_eq!(captured.poll_ordinal(), ordinal(poll + 2));
            send_input.send(captured).unwrap();
            let received = receive_input.recv().unwrap();
            if late {
                assert!(waiting_delivery
                    .insert(received.poll_ordinal(), received)
                    .is_none());
            } else {
                session.ingest_bundle(received).unwrap();
            }
            if late && poll == 3 {
                session
                    .ingest_bundle(waiting_delivery.remove(&ordinal(4)).unwrap())
                    .unwrap();
            }
            set_controller_state(0, if late { 0x8000 } else { 0x4000 }, 100, -100);
            initialize_controller_manager_for_test_channels(plan.channels);
            start_controller_poll(queue, ControllerPollKind::Read, usize::from(plan.channels))
                .unwrap();
            let deadline = crate::next_device_deadline().unwrap();
            if late && (poll == 2 || poll == 3 || poll == 5) {
                let wait = ControllerInputWait {
                    ordinal: ordinal(poll),
                };
                for _ in 0..2 {
                    assert_eq!(
                        crate::advance_virtual_time(deadline).controller_input_wait(),
                        Some(wait)
                    );
                    assert_eq!(
                        simulation_state_digest(),
                        Err(SimulationStateDigestError::Waiting(wait))
                    );
                    trace.waits += 1;
                }
                session
                    .ingest_bundle(waiting_delivery.remove(&ordinal(poll)).unwrap())
                    .unwrap();
            }
            assert_eq!(
                crate::advance_virtual_time(deadline).controller_input_wait(),
                None
            );
            let committed = last_committed_controller_poll().unwrap();
            assert_eq!(committed.ordinal, ordinal(poll));
            assert_eq!(committed.bundle, scripted_bundle(poll));
            assert_eq!(
                committed.ports_read.len(),
                usize::from(plan.channels.min(3))
            );
            drain_si_completion(queue);
            let mut get = ctx_zeroed();
            get.r4 = 0x8000_0000 | u64::from(PAD_BASE);
            // SAFETY: the pad outputs fit the registered physical allocation.
            unsafe { osContGetReadData_recomp(rdram.as_mut_ptr(), &mut get) };
            if flip_rdram_at == Some(poll) {
                rdram[0x100] ^= 1;
            }
            let digest = simulation_state_digest().unwrap();
            trace.polls.push(digest);
            send_digest
                .send(
                    session
                        .record_local_digest(committed.ordinal, digest)
                        .unwrap(),
                )
                .unwrap();
            match session.receive_remote_digest(receive_digest.recv().unwrap()) {
                Ok(()) => {}
                Err(LockstepSessionError::Desync(LockstepDesyncError(report))) => {
                    trace.desync = Some(report);
                    break;
                }
                Err(error) => panic!("unexpected loopback error: {error}"),
            }
        }
        if trace.desync.is_none() {
            assert_eq!(
                crate::advance_virtual_time(crate::sim_time() + 1).controller_input_wait(),
                None
            );
            trace.end = Some(simulation_state_digest().unwrap());
        }
        drop(gate);
        reset();
        trace
    }

    fn run_pair(flip_rdram_at: Option<u64>) -> (PeerTrace, PeerTrace) {
        let (input_a, input_to_b) = channel();
        let (input_b, input_to_a) = channel();
        let (digest_a, digest_to_b) = channel();
        let (digest_b, digest_to_a) = channel();

        std::thread::scope(|scope| {
            let a =
                scope.spawn(|| run_peer(true, None, input_a, input_to_a, digest_a, digest_to_a));
            let b = scope.spawn(|| {
                run_peer(
                    false,
                    flip_rdram_at,
                    input_b,
                    input_to_b,
                    digest_b,
                    digest_to_b,
                )
            });
            (a.join().unwrap(), b.join().unwrap())
        })
    }

    #[test]
    fn lockstep_delay_two_matches_across_retries_and_reordered_delivery() {
        let (a, b) = run_pair(None);
        assert_eq!(a.waits, 6);
        assert_eq!(b.waits, 0);
        assert_eq!(a.polls.len(), PLANS.len());
        assert_eq!(a.polls, b.polls);
        assert_eq!(a.end.expect("peer A ended"), b.end.expect("peer B ended"));
    }

    #[test]
    fn lockstep_reports_the_first_divergent_poll_on_both_peers() {
        let (a, b) = run_pair(Some(3));
        assert_eq!(&a.polls[..3], &b.polls[..3]);
        assert_eq!(a.polls.len(), 4);
        assert_eq!(b.polls.len(), 4);
        assert_ne!(a.polls[3], b.polls[3]);
        assert_eq!(
            a.desync,
            Some(DesyncReport {
                ordinal: ordinal(3),
                local: a.polls[3],
                remote: b.polls[3]
            })
        );
        assert_eq!(
            b.desync,
            Some(DesyncReport {
                ordinal: ordinal(3),
                local: b.polls[3],
                remote: a.polls[3]
            })
        );
    }

    #[test]
    fn resume_held_controller_time_target_matches_ready_peer_past_si_deadline() {
        // Peer A has poll 0 ready when a commit crosses an SI poll at D < T;
        // Peer B misses poll 0 at D (holding T), then resumes via
        // `resume_held_controller_time_target()` once poll 0 arrives. Both must
        // land at exact time T with `held_target == None` and identical digests.
        let run = |deliver_before_commit: bool| -> (u64, SimulationStateDigest) {
            reset();
            let mut rdram = physical_rdram();
            register_rdram(&mut rdram);
            let queue = register_si_queue();
            let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
            let (ingress, source) =
                bounded_input_loopback(SESSION, ports, NonZeroUsize::new(4).unwrap(), ordinal(0))
                    .unwrap();
            let guard =
                AuthoritativeControllerInput::install(Box::new(source), SESSION, ports, ordinal(0))
                    .unwrap();
            let bundle = InputBundle::try_new(
                SESSION,
                ordinal(0),
                [(
                    ControllerPort::PORT_1,
                    ContInput {
                        button: 0x8000,
                        stick_x: 12,
                        stick_y: -34,
                    },
                )],
            )
            .unwrap();
            if deliver_before_commit {
                ingress.try_submit(bundle).unwrap();
            }

            initialize_controller_manager_for_test_channels(1);
            start_controller_poll(queue, ControllerPollKind::Read, 1).unwrap();
            let d = crate::next_device_deadline().unwrap();
            let t = d + 250;
            let first = crate::advance_virtual_time(t);
            if deliver_before_commit {
                assert_eq!(first.controller_input_wait(), None);
            } else {
                let wait = first
                    .controller_input_wait()
                    .expect("late peer must hold on missing poll 0");
                assert_eq!(wait.ordinal, ordinal(0));
                assert_eq!(crate::sim_time(), 0);
                assert_eq!(
                    simulation_state_digest(),
                    Err(SimulationStateDigestError::Waiting(wait))
                );
                // Retrying while still missing leaves time and wait unchanged.
                assert_eq!(
                    crate::resume_held_controller_time_target().controller_input_wait(),
                    Some(wait)
                );
                assert_eq!(crate::sim_time(), 0);

                ingress.try_submit(bundle).unwrap();
                let resumed = crate::resume_held_controller_time_target();
                assert_eq!(resumed.controller_input_wait(), None);
            }

            let committed = last_committed_controller_poll().expect("poll 0 committed");
            assert_eq!(committed.ordinal, ordinal(0));
            assert_eq!(committed.at.get(), d);
            assert_eq!(crate::sim_time(), t);
            assert_eq!(crate::si::held_controller_time_target(), None);
            let digest = simulation_state_digest().expect("digest must succeed at T > D");
            drop(guard);
            reset();
            (crate::sim_time(), digest)
        };

        let (_, ready_digest) = run(true);
        let (_, late_digest) = run(false);
        assert_eq!(ready_digest, late_digest);
    }
}
