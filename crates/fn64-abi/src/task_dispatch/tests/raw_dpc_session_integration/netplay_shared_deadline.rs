//! A missing authoritative SI controller poll at the same deadline as a raw-DPC
//! retirement must not let the renderer progress.
//!
//! The SI event is scheduled before the batch's retirement, so at the shared
//! deadline it is the first event. Admission therefore runs before the
//! deadline's renderer settlement: a `Missing` result may not join the worker,
//! copy back, raise DP or move any clock, however often the host retries. The
//! worker is gated and a blocking join panics, so a retry that settles the
//! renderer fails loudly instead of racing.

use super::audio_priority_join::{
    device_now, dp_pending, forbid_blocking_join, register_gated_threaded_backend,
    start_gated_batch, SP_STEPS,
};
use super::*;
use fn64_runtime::{
    bounded_input_loopback, ContInput, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
    InputBundle, NetplaySessionId,
};

const SESSION: NetplaySessionId = NetplaySessionId::from_bytes([0x3c; 16]);
const PIF_PACKET: u32 = 0x8000;

#[derive(Debug, PartialEq, Eq)]
struct Observed {
    sim_time: u64,
    device_now: u64,
    next_deadline: Option<u64>,
    render_pending: bool,
    dp_pending: bool,
    si_pending: bool,
    retirements: Vec<(u64, bool)>,
    rdram_digest: u64,
}

fn rdram_digest(rdram: &[u8]) -> u64 {
    rdram.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn observe(rdram: &[u8]) -> Observed {
    Observed {
        sim_time: crate::sim_time(),
        device_now: device_now(),
        next_deadline: with_host(|host| host.device_fabric.next_deadline().map(|at| at.get())),
        render_pending: crate::task_dispatch::async_lle_render_pending(),
        dp_pending: dp_pending(),
        si_pending: with_host(|host| host.device_fabric.pending_si_request().is_some()),
        retirements: with_host(|host| {
            host.device_fabric
                .pending_dpc_retirements()
                .map(|retirement| (retirement.deadline().get(), retirement.redeemed()))
                .collect()
        }),
        rdram_digest: rdram_digest(rdram),
    }
}

#[test]
fn a_missing_si_poll_at_a_raw_dpc_retirement_deadline_leaves_the_renderer_untouched() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });

    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let (ingress, source) = bounded_input_loopback(
        SESSION,
        ports,
        std::num::NonZeroUsize::new(2).unwrap(),
        ControllerPollOrdinal::ZERO,
    )
    .unwrap();
    let _guard = crate::AuthoritativeControllerInput::install(
        Box::new(source),
        SESSION,
        ports,
        ControllerPollOrdinal::ZERO,
    )
    .unwrap();
    let packet = [1u8, 4, 0x01, 0, 0, 0, 0, 0xFE];
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        view.write_logical_bytes(RdramAddr::from_offset(PIF_PACKET), &packet);
        view.write_logical_bytes(RdramAddr::from_offset(PIF_PACKET + 63), &[1]);
    }

    // The retirement lands `SP_STEPS + 1` cycles after the handoff (asserted
    // against the real deadline below); start the SI transaction first, with a
    // latency that lands on exactly that cycle, so it is ordered first there.
    let start = device_now();
    let predicted = start + SP_STEPS + 1;
    with_host(|host| {
        host.device_fabric
            .set_si_latency(fn64_runtime::Cycles::new(predicted - start))
    });
    let mut dma = ctx_zeroed();
    dma.r4 = 1;
    dma.r5 = 0x8000_0000 | u64::from(PIF_PACKET);
    unsafe { crate::__osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut dma) };
    assert_eq!(dma.r2, 0);
    let parked = start_gated_batch(&mut rdram, &gate, SP_STEPS);
    assert_eq!(
        parked.deadline, predicted,
        "SI and the retirement share one cycle"
    );
    let deadline = parked.deadline;

    let forbidden = forbid_blocking_join("a missing SI poll at the shared retirement deadline");
    let first = crate::advance_virtual_time(deadline);
    assert!(
        first.controller_input_wait().is_some(),
        "the poll must wait"
    );
    let held = observe(&rdram);
    assert!(
        held.device_now < deadline,
        "the shared deadline must not be reached"
    );
    assert!(held.render_pending, "the worker batch must stay unjoined");
    assert!(
        !held.dp_pending,
        "DP must not be raised while the poll waits"
    );
    assert!(held.si_pending);
    for attempt in 0..4 {
        let retry = crate::advance_virtual_time(deadline);
        assert_eq!(
            retry.controller_input_wait(),
            first.controller_input_wait(),
            "attempt {attempt}"
        );
        assert_eq!(observe(&rdram), held, "attempt {attempt} advanced state");
    }
    forbidden.disarm();

    let release = gate.release.clone();
    crate::task_dispatch::set_before_blocking_render_join_hook(move || {
        release.send(()).unwrap();
    });
    ingress
        .try_submit(
            InputBundle::try_new(
                SESSION,
                ControllerPollOrdinal::ZERO,
                [(ControllerPort::PORT_1, ContInput::default())],
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        crate::advance_virtual_time(deadline).controller_input_wait(),
        None
    );
    assert!(crate::last_committed_controller_poll().is_some());
    assert!(dp_pending(), "the retirement commits once the poll does");
    assert!(!crate::task_dispatch::async_lle_render_pending());
    drop(gate);
    teardown();
}
