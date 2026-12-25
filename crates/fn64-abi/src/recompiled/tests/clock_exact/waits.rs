//! Step 3: nothing depends on how often the host stops.
use super::*;

/// Wait for SIG0, then `TAIL` instructions, then BREAK.
pub(super) fn start_rsp_wait(tail: usize) {
    let mut words = vec![0x4002_2000u32, 0x3042_0080, 0x1040_fffd, 0];
    words.extend(vec![0; tail]);
    words.push(0x0000_000d);
    kick_rsp(&words);
}

pub(super) fn kick_rsp(words: &[u32]) {
    let bytes: Vec<u8> = words.iter().copied().flat_map(u32::to_be_bytes).collect();
    with_host(|host| {
        let imem = fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0);
        host.device_fabric
            .rsp_memory_mut()
            .write_bytes(imem, &bytes)
            .unwrap();
    });
    crate::pi::set_live_sp_pc(0);
    assert!(crate::pi::write_live_device_mmio(SP_STATUS, 1));
}

/// Read from the trace: one long guest slice can cover the signal and the halt.
pub(super) fn sp_halted_at() -> Option<u64> {
    with_host(|host| {
        let mut trace = host.device_fabric.trace().iter();
        trace
            .find(|event| {
                matches!(
                    event.kind,
                    fn64_runtime::DeviceTraceKind::RcpTaskComplete(_)
                )
            })
            .map(|event| event.at.get())
    })
}

#[derive(Clone, Copy, Debug)]
enum HostStep {
    None,
    /// The host asks for the time it already has.
    Idle,
}

/// The guest sets SIG0 with its fourth word. Returns the cycle the RSP halts.
fn signal_run(lane: Lane, budget: u32, unrelated: u64, host: HostStep) -> Option<u64> {
    let program = program!(XSIGNAL, xsignal, xsignal_sparse, xsignal_fixed);
    let setup = Setup {
        budget,
        status: 0,
        pi_latency: unrelated,
        stored: SP_SET_SIG0,
        ..Setup::default()
    };
    let guest = Guest::boot(lane, &program, &setup)?;
    start_rsp_wait(900);
    guest.arm_pi();
    let mut asked = false;
    loop {
        if let Some(at) = sp_halted_at() {
            return Some(at);
        }
        assert!(crate::sim_time() < 40_000, "the RSP never saw SIG0");
        assert!(crate::run_one_step());
        let signalled = crate::pi::live_sp_status() & fn64_runtime::SP_STATUS_YIELD != 0;
        if signalled && !asked && matches!(host, HostStep::Idle) {
            asked = true;
            crate::advance_virtual_time(crate::sim_time());
        }
    }
}

fn rsp_wait_ignores_unrelated_events(lane: Lane, report: &mut Report) {
    let at = |unrelated| signal_run(lane, 4096, unrelated, HostStep::None);
    report.check("PI completes at 9,000, not 5,000", at(9_000), at(5_000));
}
fn rsp_wait_ignores_host_steps(lane: Lane, report: &mut Report) {
    let at = |host| signal_run(lane, 64, 9_000, host);
    report.check(
        "one host step with nothing due",
        at(HostStep::Idle),
        at(HostStep::None),
    );
}
fn rsp_wait_ignores_slice_cuts(lane: Lane, report: &mut Report) {
    let at = |budget| signal_run(lane, budget, 9_000, HostStep::None);
    for budget in [5, 6, 7, 64, 1023] {
        report.check(format_args!("budget {budget}"), at(budget), at(4096));
    }
}
#[test]
fn s3_an_unrelated_event_does_not_move_an_rsp_completion() {
    verify(DYNAMIC, rsp_wait_ignores_unrelated_events);
}
#[test]
fn s3_a_host_step_with_nothing_due_does_not_move_an_rsp_completion() {
    verify(DYNAMIC, rsp_wait_ignores_host_steps);
}
#[test]
fn control_a_slice_cut_with_nothing_due_does_not_move_an_rsp_completion() {
    verify(DYNAMIC, rsp_wait_ignores_slice_cuts);
}

/// Three PI transfers queue at cycle 0, each complete in the cycle it starts.
/// The PI manager starts the next one after the device queue has run, so it is
/// new work in a cycle whose queue pass is over. The host asks only for the
/// time it already has.
#[test]
fn s3_work_inserted_after_the_queue_pass_runs_in_the_same_cycle() {
    use fn64_runtime::{DeviceTraceKind, DmaDirection, PiDeviceAddress, RdramAddr};
    let _clock = super::super::clock_oracle::ClockGuard::capture();
    let mut ram = vec![0u8; RAM];
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    crate::load_rom(vec![0; 0x100]);
    with_host(|host| {
        host.device_fabric = fn64_runtime::DeviceFabric::new(
            fn64_runtime::PiDma::new(fn64_runtime::InMemoryRom::new(vec![0; 0x100])),
            crate::LivePiTiming::Fixed(fn64_runtime::FixedPiTiming(fn64_runtime::Cycles::ZERO)),
        );
    });
    select_clock(TimingRevision::Issue);
    for transfer in 0..3 {
        assert!(crate::pi::start_raw_pi_dma(
            ram.as_mut_ptr(),
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0x1000 + 8 * transfer),
            PiDeviceAddress::RomOffset(0),
            8,
            "queue-pass test",
        ));
    }
    let left = |target| {
        crate::advance_virtual_time(target);
        with_host(|host| host.pending_pi_completions.len())
    };
    assert_eq!(left(0), 0, "transfers still due at the target");
    let completed = with_host(|host| {
        let trace = host.device_fabric.trace().iter();
        trace
            .filter(|event| event.kind == DeviceTraceKind::PiBusyCleared)
            .map(|event| event.at.get())
            .collect::<Vec<_>>()
    });
    assert_eq!(completed, [0, 0, 0]);
}
