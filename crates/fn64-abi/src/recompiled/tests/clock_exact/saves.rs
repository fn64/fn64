//! Step 2: saves keep the last executed word and the revision.
use super::*;

/// Count as read after a load and its consumer. The load runs at 3, so its
/// consumer at 5 (UM 4.6.5) and the read at 6.
fn save_between_load_and_use(lane: Lane, report: &mut Report) {
    let program = program!(XSAVE, xsave, xsave_sparse, xsave_fixed);
    for save in [false, true] {
        // The stub, two words and the load.
        let setup = Setup {
            budget: 4,
            pi_latency: 40,
            ..Setup::default()
        };
        let Some(guest) = Guest::boot(lane, &program, &setup) else {
            return;
        };
        guest.arm_pi();
        assert!(crate::run_one_step());
        assert_eq!(crate::sim_time(), 4, "the cut is after the load");
        assert_eq!(cpi::predecessor(), Some(program.words[2]));
        if save {
            let state = crate::save_state::capture().expect("a cut between words can be saved");
            crate::save_state::LoadableState::decode(&state)
                .unwrap()
                .restore()
                .unwrap();
        }
        assert!(guest.run_to_handler());
        report.check(format_args!("save {save}"), guest.get(RECORD + 0x18), 6 / 2);
    }
}
lanes!(
    #[ignore = "#1087 step 2: a save drops the load-use stall"]
    s2_a_save_between_a_load_and_its_use_keeps_the_stall_dynamic,
    s2_a_save_between_a_load_and_its_use_keeps_the_stall_native,
    save_between_load_and_use
);

#[test]
#[ignore = "#1087 step 2: a save does not say which clock made it"]
fn s2_a_save_from_another_clock_is_refused() {
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    let setup = Setup {
        pi_latency: 5_000,
        ..Setup::default()
    };
    let guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
    guest.arm_pi();
    assert!(crate::run_one_step());
    let state = crate::save_state::capture().unwrap();
    select_clock(TimingRevision::Block);
    let loaded = crate::save_state::LoadableState::decode(&state).and_then(|s| s.restore());
    assert!(
        loaded.is_err(),
        "an issue-clock save loaded into the block clock"
    );
}
