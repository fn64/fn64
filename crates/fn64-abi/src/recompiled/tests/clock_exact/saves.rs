//! Step 2: saves keep the last executed word and the revision.
use super::*;
use crate::save_state::{capture, LoadableState, SaveStateError};

#[derive(Clone, Copy, Debug)]
enum Save {
    None,
    /// Saving continues from the encoded state, so it can disturb the game too.
    Taken,
    /// Loaded once the game has run on, over other tags and another last word.
    Loaded,
}

/// Count as read after a load and its consumer. The load runs at 3, so its
/// consumer runs at 5 (UM 4.6.5) and the read at 6, wherever the save falls.
/// Cuts after an odd and an even cycle cover both Count phases.
fn save_at_every_cut(lane: Lane, report: &mut Report) {
    let program = program!(XSAVE, xsave, xsave_sparse, xsave_fixed);
    for budget in 2..=8 {
        for save in [Save::None, Save::Taken, Save::Loaded] {
            let setup = Setup {
                budget,
                pi_latency: 40,
                ..Setup::default()
            };
            let Some(guest) = Guest::boot(lane, &program, &setup) else {
                return;
            };
            guest.arm_pi();
            assert!(crate::run_one_step());
            if !matches!(save, Save::None) {
                let last = cpi::predecessor();
                let state = capture().expect("a cut between words can be saved");
                if matches!(save, Save::Loaded) {
                    assert!(guest.run_to_handler());
                    cpi::reset_icache();
                    LoadableState::decode(&state).unwrap().restore().unwrap();
                }
                report.check(
                    format_args!("budget {budget}, {save:?}, last word"),
                    cpi::predecessor(),
                    last,
                );
            }
            assert!(guest.run_to_handler());
            report.check(
                format_args!("budget {budget}, {save:?}, Count"),
                guest.get(RECORD + 0x18),
                6 / 2,
            );
        }
    }
}
lanes!(
    s2_a_save_at_any_cut_keeps_the_stall_dynamic,
    s2_a_save_at_any_cut_keeps_the_stall_native,
    save_at_every_cut
);

#[test]
fn s2_a_save_from_another_clock_is_refused() {
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    for (made, loaded) in [
        (TimingRevision::Issue, TimingRevision::Block),
        (TimingRevision::Block, TimingRevision::Issue),
    ] {
        let setup = Setup {
            pi_latency: 5_000,
            ..Setup::default()
        };
        let guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
        select_clock(made);
        guest.arm_pi();
        assert!(crate::run_one_step());
        let state = LoadableState::decode(&capture().unwrap()).unwrap();
        select_clock(loaded);
        assert!(crate::run_one_step());
        let before = (crate::sim_time(), cpi::predecessor(), cpi::icache_tags());
        assert!(
            matches!(state.restore(), Err(SaveStateError::Incompatible(_))),
            "a save made on {made:?} loaded on {loaded:?}"
        );
        // A refusal changes nothing.
        assert_eq!(
            before,
            (crate::sim_time(), cpi::predecessor(), cpi::icache_tags())
        );
    }
}

/// Peers whose next word would cost differently are not in the same state.
/// Digests recorded on the block clock keep their value.
#[test]
fn s2_peers_compare_the_last_word_and_the_cache_tags() {
    use fn64_runtime::{
        bounded_input_loopback, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
        NetplaySessionId,
    };
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    let guest = Guest::boot(Lane::Dynamic, &program, &Setup::default()).unwrap();
    let session = NetplaySessionId::from_bytes([0x87; 16]);
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let first = ControllerPollOrdinal::new(0);
    let one = std::num::NonZeroUsize::new(1).unwrap();
    let (_ingress, source) = bounded_input_loopback(session, ports, one, first).unwrap();
    let _input =
        crate::AuthoritativeControllerInput::install(Box::new(source), session, ports, first)
            .unwrap();
    let digest = || crate::simulation_state_digest().unwrap();

    let base = digest();
    cpi::retire_straight(0x8fa8_0000);
    let after_load = digest();
    assert_ne!(base, after_load);
    cpi::flush_predecessor();
    assert_eq!(base, digest());
    cpi::icache_op(0, PC, None);
    assert_ne!(base, digest());

    select_clock(TimingRevision::Block);
    let block = digest();
    cpi::reset_icache();
    assert_eq!(block, digest());
    drop(guest);
}
