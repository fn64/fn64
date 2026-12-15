use super::*;

fn counters(fabric: &mut DeviceFabric<InMemoryRom, TestTiming>) -> [u32; 4] {
    [
        DPC_CLOCK_REG,
        DPC_BUFBUSY_REG,
        DPC_PIPEBUSY_REG,
        DPC_TMEM_REG,
    ]
    .map(|register| fabric.read_mmio(register).unwrap())
}

/// A guest that samples CLOCK before and after a frame and divides by the
/// delta needs it to advance with device time even while the DP is idle.
#[test]
fn dpc_clock_advances_two_rdp_clocks_per_three_master_cycles_while_idle() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.advance_to(at(3_000), &mut rdram).unwrap();
    assert_eq!(counters(&mut fabric), [2_000, 0, 0, 0]);
    fabric.advance_to(at(3_002), &mut rdram).unwrap();
    assert_eq!(counters(&mut fabric)[0], 2_001);
    let snapshot = fabric.snapshot();
    assert_eq!(
        [
            snapshot.dpc_clock,
            snapshot.dpc_busy,
            snapshot.dpc_pipe_busy,
            snapshot.dpc_tmem_busy,
        ],
        [2_001, 0, 0, 0]
    );
    assert_eq!(fabric.rsp_execution_state().dpc_clock, 2_001);
}

/// Projection from the absolute timeline keeps the 2:3 phase, so splitting an
/// interval into single cycles accrues exactly what one step does.
#[test]
fn dpc_clock_accrual_is_additive_across_any_split() {
    let mut stepped = fabric();
    let mut whole = fabric();
    let mut rdram = Rdram::new(64);
    for cycle in 1..=1_000 {
        stepped.advance_to(at(cycle), &mut rdram).unwrap();
    }
    whole.advance_to(at(1_000), &mut rdram).unwrap();
    assert_eq!(counters(&mut stepped), counters(&mut whole));
    assert_eq!(counters(&mut whole)[0], 666);
}

/// CLEAR_CLOCK zeroes the counter at the current instant; later accrual keeps
/// the absolute phase rather than restarting it at the clear. A clock restarted
/// at the clear would read 0 one master cycle later; the absolute phase
/// crosses an RDP clock edge between cycles 4 and 5.
#[test]
fn dpc_clock_counter_clear_rebases_at_the_current_instant() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.advance_to(at(4), &mut rdram).unwrap();
    assert_eq!(counters(&mut fabric)[0], 2);
    fabric
        .write_mmio(DPC_STATUS_REG, DPC_STATUS_CLEAR_CLOCK_COUNTER_COMMAND)
        .unwrap();
    assert_eq!(counters(&mut fabric)[0], 0);
    fabric.advance_to(at(5), &mut rdram).unwrap();
    assert_eq!(counters(&mut fabric)[0], 1);
}

/// The counters live in the public 24-bit domain and wrap there.
#[test]
fn dpc_counters_wrap_at_twenty_four_bits() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    let mut state = fabric.rsp_execution_state();
    state.dpc_clock = DPC_COUNTER_MASK;
    fabric.commit_complete_rsp_execution_state(state).unwrap();
    fabric.advance_to(at(3), &mut rdram).unwrap();
    assert_eq!(counters(&mut fabric)[0], 1);
}

/// BUFBUSY, PIPEBUSY and TMEM advance only across the modeled DP busy
/// interval (admission through retirement), never beyond CLOCK.
#[test]
fn dpc_busy_counters_advance_only_while_the_dp_is_busy() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.advance_to(at(10), &mut rdram).unwrap();
    let submission = fabric
        .request_dpc_submission(DpcSubmissionSource::Dmem, 0x100, 0x128)
        .unwrap()
        .expect("an unfrozen DPC submission is admitted");
    let ticket = fabric
        .hand_off_dpc_batch(
            submission.token,
            Cycles::new(500),
            DpcRetirementCompletion::FullSync,
        )
        .unwrap();
    fabric.commit_dpc_submission(submission.token).unwrap();
    fabric.redeem_dpc_retirement(ticket).unwrap();
    // RDP clocks through an instant are floor(2t/3): 6 at t=10, 173 at
    // t=260, 340 at t=510, 673 at t=1010.
    fabric.advance_to(at(260), &mut rdram).unwrap();
    assert_eq!(counters(&mut fabric), [173, 167, 167, 167]);

    fabric.advance_to(at(1_010), &mut rdram).unwrap();
    assert!(!fabric.snapshot().dp_busy);
    assert_eq!(counters(&mut fabric), [673, 334, 334, 334]);
}
