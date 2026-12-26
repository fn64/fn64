//! The block clock is the one in play, and #1087 must not move it. Each digest
//! covers every step of the runs below: guest time, device time, the device
//! trace, what the handler saw and how the RSP ended.
//!
//! The digests were taken when a slice began to end at the next device event
//! (simulation protocol 24). A change to the block clock on purpose needs new
//! digests and a new `SIMULATION_PROTOCOL_VERSION`, which stamps recordings and
//! peers. `TimingRevision` names the clock a native artifact was built for, and
//! changes only when the artifact does.
use super::*;
use sha2::Digest;
use std::fmt::Write;

const BUDGETS: [u32; 4] = [5, 7, 64, 4096];

fn programs() -> [Program; 7] {
    [
        program!(XMIXED, xmixed, xmixed_sparse, xmixed_fixed),
        program!(XJAL, xjal, xjal_sparse, xjal_fixed),
        program!(XDMA, xdma, xdma_sparse, xdma_fixed),
        program!(XACK, xack, xack_sparse, xack_fixed),
        program!(XCART, xcart, xcart_sparse, xcart_fixed),
        program!(XSPIN, xspin, xspin_sparse, xspin_fixed),
        program!(XSIGNAL, xsignal, xsignal_sparse, xsignal_fixed),
    ]
}

/// One run with a PI transfer due, Compare due and, for `rsp`, an RSP that
/// polls SIG0. `host` asks for the time it already has after each third step.
fn record(out: &mut String, lane: Lane, program: &Program, budget: u32, rsp: bool, host: bool) {
    let setup = Setup {
        budget,
        status: IE | IM_RCP | IM_TIMER,
        pi_latency: 900,
        stored: if rsp { SP_SET_SIG0 } else { 7 },
        clock: TimingRevision::Block,
        ..Setup::default()
    };
    let guest = Guest::boot(lane, program, &setup).expect("every lane has a runner");
    if rsp {
        waits::start_rsp_wait(900);
    }
    if program.words == code::XDMA {
        guest.aim_pi(); // its own store starts the transfer
    } else {
        guest.arm_pi();
    }
    guest.arm_compare(2_000);
    let mut step = 0;
    while crate::sim_time() < 20_000 && step < 3_000 {
        assert!(crate::run_one_step());
        step += 1;
        if host && step % 3 == 0 {
            crate::advance_virtual_time(crate::sim_time());
        }
        let device = with_host(|host| host.device_fabric.now().get());
        write!(out, "{},{device};", crate::sim_time()).unwrap();
    }
    let seen = (0..8)
        .map(|i| guest.get(RECORD + 4 * i))
        .collect::<Vec<_>>();
    let sp = (crate::pi::live_sp_status(), crate::pi::live_sp_halt_wait());
    with_host(|host| writeln!(out, "{seen:x?} {sp:x?} {:?}", host.device_fabric.trace()).unwrap());
    // Under Compare's interrupt the handler spins, so an RSP may still wait.
    crate::task_dispatch::abandon_lle_poll();
}

fn digest(lane: Lane) -> String {
    let mut out = String::new();
    for program in &programs() {
        let rsp = program.words == code::XSIGNAL;
        for budget in BUDGETS {
            for host in [false, true] {
                record(&mut out, lane, program, budget, rsp, host);
            }
        }
    }
    let digest = sha2::Sha256::digest(out.as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn control_the_block_clock_keeps_its_traces() {
    let seen = [Lane::Dynamic, Lane::Dense, Lane::Sparse, Lane::Fixed].map(digest);
    assert_eq!(seen, ["138772f32e43985e"; 4]);
}

/// `addiu t1,t1,1 / sw t1,-0x100(sp) / b -3 / nop`: four cycles a pass, and the
/// store keeps it from being batched as an idle loop.
const STORES: [u32; 4] = [ADDIU_T1, 0xafa9_ff00, 0x1000_fffd, 0];

/// A transfer that is in flight when a slice begins ends that slice, however
/// much of the 4,096-instruction budget is left. The guest gets its interrupt
/// and its bytes on the cycle they are due. One cycle more passes only when the
/// deadline falls between a branch and its delay slot.
#[test]
fn a_slice_ends_at_a_pending_device_deadline() {
    let program = Program { words: STORES.to_vec().leak(), at: PC, native: [None; 3] };
    for due in (500..3_500).step_by(37) {
        let setup = Setup { pi_latency: due, clock: TimingRevision::Block, ..Setup::default() };
        let guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
        guest.put(0x8000_5000, 0xffff_ffff);
        guest.arm_pi();
        let raised = || with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi));
        while !raised() {
            assert_eq!(guest.get(0x8000_5000), 0xffff_ffff);
            assert!(crate::run_one_step());
        }
        let split = u64::from(due % 4 == 0);
        assert_eq!(crate::sim_time() - due, split, "due at {due}");
        assert_eq!(guest.get(0x8000_5000), 0, "the ROM is zero");
        // The stub ran on cycle 0, so pass n adds to t1 on cycle 4n - 3.
        let passes = (due + split + 2) / 4;
        assert_eq!(u64::from(guest.taken().unwrap().t1), passes, "due at {due}");
    }
}
