//! A missing authoritative SI controller poll at the same deadline as a raw-DPC
//! retirement must not let the renderer progress.
//!
//! The SI event is scheduled before the batch's retirement, so at the shared
//! deadline it is the first event. Admission therefore runs before the
//! deadline's renderer settlement: a `Missing` result may not join the worker,
//! copy back, raise DP or move any clock, however often the host retries. The
//! worker is gated and a blocking join panics, so a retry that settles the
//! renderer fails loudly instead of racing.
//!
//! The second fixture orders an SP DMA before the SI read at that deadline,
//! so pre-admission cannot decide; the pre-DPC SI gate must still hold the
//! poll before the retirement joins the worker.

use super::audio_priority_join::{
    device_now, dp_pending, forbid_blocking_join, register_gated_threaded_backend,
    rsp_cycles_landing_at, start_gated_batch, SP_MASTER_CYCLES, SP_RSP_CYCLES,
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
    // The read DMA below executes this parsed frame; it is the transfer the
    // poll gates.
    crate::test_support::configure_raw_joybus_frame(
        &mut rdram,
        PIF_PACKET,
        &crate::test_support::port1_read_buttons_frame(),
    );

    // The retirement lands `SP_MASTER_CYCLES + 1` cycles after the handoff (asserted
    // against the real deadline below); start the SI transaction first, with a
    // latency that lands on exactly that cycle, so it is ordered first there.
    let start = device_now();
    let predicted = start + SP_MASTER_CYCLES + 1;
    with_host(|host| {
        host.device_fabric
            .set_si_latency(fn64_runtime::Cycles::new(predicted - start))
    });
    let mut dma = ctx_zeroed();
    dma.r4 = 0;
    dma.r5 = 0x8000_0000 | u64::from(PIF_PACKET);
    unsafe { crate::__osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut dma) };
    assert_eq!(dma.r2, 0);
    let parked = start_gated_batch(&mut rdram, &gate, SP_RSP_CYCLES);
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

const SP_DMEM: u64 = 0xFFFF_FFFF_A400_0000;
const SP_MEM_ADDR: u64 = 0xFFFF_FFFF_A404_0000;
const SP_DRAM_ADDR: u64 = 0xFFFF_FFFF_A404_0004;
const SP_WR_LEN: u64 = 0xFFFF_FFFF_A404_000C;
const SP_DMA_SCRATCH: u32 = 0x9000;
/// An SP DMA completes `sp_dma_setup_cycles` (8) plus one cycle per 8 bytes
/// after it starts (asserted below); 2 KiB puts it past the batch's minimum
/// retirement latency.
const SP_DMA_BYTES: u32 = 0x800;

/// Exact interleaving closed: `SP DMA -> SI read -> DPC retirement` share one
/// deadline. The SI read is not first, so boundary pre-admission defers, and
/// a read is not the write the pre-DPC gate used to exclude: the host must
/// still commit the SP DMA, hold the missing poll at the SI turn, and never
/// join the gated worker for the later retirement.
#[test]
fn a_missing_si_read_poll_after_a_same_cycle_sp_dma_holds_before_the_dpc_retirement() {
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
    crate::test_support::configure_raw_joybus_frame(
        &mut rdram,
        PIF_PACKET,
        &crate::test_support::port1_read_buttons_frame(),
    );

    // The batch cannot retire sooner than its RSP program allows, so the SP
    // DMA is sized to land on a cycle the retirement can share: queue it
    // first, then aim SI and the batch at its deadline.
    let start = device_now();
    for index in 0..16u64 {
        assert!(crate::pi::write_raw_mmio_word(SP_DMEM + 4 * index, 0x5A5A_0000 | index as u32));
    }
    assert!(crate::pi::write_raw_mmio_word(SP_MEM_ADDR, 0));
    assert!(crate::pi::write_raw_mmio_word(SP_DRAM_ADDR, SP_DMA_SCRATCH));
    assert!(crate::pi::write_raw_mmio_word(SP_WR_LEN, SP_DMA_BYTES - 1));
    let predicted = with_host(|host| host.device_fabric.next_deadline())
        .expect("SP DMA scheduled")
        .get();
    assert_eq!(predicted, start + 8 + u64::from(SP_DMA_BYTES) / 8);
    with_host(|host| {
        host.device_fabric
            .set_si_latency(fn64_runtime::Cycles::new(predicted - start))
    });
    let mut dma = ctx_zeroed();
    dma.r4 = 0;
    dma.r5 = 0x8000_0000 | u64::from(PIF_PACKET);
    unsafe { crate::__osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut dma) };
    assert_eq!(dma.r2, 0);
    let parked = start_gated_batch(&mut rdram, &gate, rsp_cycles_landing_at(predicted - start - 1));
    assert_eq!(
        parked.deadline, predicted,
        "SP DMA, SI and the retirement share one cycle"
    );
    let deadline = parked.deadline;
    let mut events =
        with_host(|host| host.device_fabric.evidence_snapshot().scheduled_events);
    events.sort_by_key(|event| (event.at, event.sequence));
    let kinds: Vec<_> = events
        .into_iter()
        .filter(|event| event.at.get() == deadline)
        .map(|event| event.kind)
        .collect();
    assert_eq!(
        kinds,
        vec![
            fn64_runtime::ScheduledDeviceEventKind::SpDma,
            fn64_runtime::ScheduledDeviceEventKind::Si,
            fn64_runtime::ScheduledDeviceEventKind::DpcRetire
        ],
        "SP DMA, then the SI read, then the retirement at the shared deadline"
    );

    let forbidden = forbid_blocking_join("a missing SI read poll behind a same-cycle SP DMA");
    let first = crate::advance_virtual_time(deadline);
    assert!(
        first.controller_input_wait().is_some(),
        "the poll must wait"
    );
    let held = observe(&rdram);
    assert!(held.render_pending, "the worker batch must stay unjoined");
    assert!(!held.dp_pending, "DP must not be raised while the poll waits");
    assert!(held.si_pending);
    assert_eq!(
        fn64_runtime::RdramView::from_storage(&rdram)
            .read_u32(fn64_runtime::RdramAddr::from_offset(SP_DMA_SCRATCH)),
        0x5A5A_0000,
        "the earlier same-cycle SP DMA committed"
    );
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

/// Exact interleaving closed: the worker is inside a handed-off batch, then
/// has finished it, while the emulation thread is still short of the
/// retirement deadline. Neither instant may change the digest a peer reports.
#[test]
fn a_digest_during_a_handed_off_batch_ignores_worker_progress_and_binds_the_batch() {
    let sample = |sp_rsp_cycles| {
        crate::load_rom(Vec::new());
        let mut rdram = rdram_with_texture_source();
        let gate = register_gated_threaded_backend(rdram.len());
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
        });
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let (_ingress, source) = bounded_input_loopback(
            SESSION,
            ports,
            std::num::NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        let guard = crate::AuthoritativeControllerInput::install(
            Box::new(source),
            SESSION,
            ports,
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        let idle = crate::simulation_state_digest().unwrap();
        let parked = start_gated_batch(&mut rdram, &gate, sp_rsp_cycles);
        crate::advance_virtual_time(parked.deadline - 1);

        let forbidden = forbid_blocking_join("a digest before the retirement deadline");
        let working = crate::simulation_state_digest().unwrap();
        gate.release.send(()).unwrap();
        gate.finished.recv().unwrap();
        assert_eq!(crate::simulation_state_digest().unwrap(), working);
        assert!(crate::task_dispatch::async_lle_render_pending());
        forbidden.disarm();

        crate::advance_virtual_time(parked.deadline);
        let retired = crate::simulation_state_digest().unwrap();
        assert_ne!(working, idle);
        assert_ne!(working, retired);
        drop(guard);
        drop(gate);
        teardown();
        (working, retired)
    };
    // ABI state is thread-local, and only a fresh thread starts the executor
    // and device clocks together.
    let fresh = || std::thread::spawn(move || sample(SP_RSP_CYCLES)).join().unwrap();
    assert_eq!(fresh(), fresh());
}
