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

/// A load replaces the tags and the last word whatever the running session
/// holds, and an absent last word replaces a present one.
#[test]
fn s2_a_load_replaces_the_cache_tags_and_the_last_word() {
    let program = program!(XSAVE, xsave, xsave_sparse, xsave_fixed);
    let _guest = Guest::boot(Lane::Dynamic, &program, &Setup::default()).unwrap();
    assert!(crate::run_one_step());
    let load = 0x8fa8_0000;
    let set = |last: Option<u32>, tag: u32| {
        cpi::restore_icache_tags(&std::array::from_fn(|line| tag + line as u32));
        cpi::restore_predecessor(last);
    };
    for (saved, live) in [(None, Some(load)), (Some(load), None)] {
        set(saved, 0x20);
        let tags = cpi::icache_tags();
        let state = LoadableState::decode(&capture().unwrap()).unwrap();
        set(live, 0x40);
        assert_ne!(cpi::icache_tags(), tags);
        state.restore().unwrap();
        assert_eq!(cpi::predecessor(), saved);
        assert_eq!(cpi::icache_tags(), tags);
    }
}

/// Fields that decode but that no session of this build can hold.
#[test]
fn s2_an_impossible_save_is_refused_before_anything_changes() {
    let program = program!(XSAVE, xsave, xsave_sparse, xsave_fixed);
    let setup = Setup {
        budget: 4,
        ..Setup::default()
    };
    let _guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
    // The entry stub, then words that leave a last one behind.
    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    let state = capture().unwrap();
    let name = state.windows(8).position(|at| at == b"issue-v2").unwrap();
    let tags = name + 8;
    assert_eq!(state[tags..tags + 8], 512u64.to_le_bytes());
    let last_word = tags + 8 + 4 * 512;
    assert_eq!(state[last_word], 1);

    // The executor's clocks follow: the running thread, the flag, the last
    // thread, the time, its bias, Count and then the phase.
    let mut time = last_word + 5;
    time += 1 + 4 * usize::from(state[time]) + 1;
    time += 1 + 4 * usize::from(state[time]);
    assert_eq!(state[time..time + 8], crate::sim_time().to_le_bytes());
    let phase = time + 20;
    assert!(state[phase] <= 1);

    let mut older_revision = state.clone();
    older_revision[tags - 1] = b'1';
    let mut short_cache = state.clone();
    short_cache[tags..tags + 8].copy_from_slice(&511u64.to_le_bytes());
    short_cache.drain(last_word - 4..last_word);
    let mut late_phase = state.clone();
    late_phase[phase] = 2;
    for (altered, reason) in [
        (older_revision, "another CPU clock"),
        (short_cache, "instruction cache"),
        (late_phase, "CPU clock is impossible"),
    ] {
        let refused = LoadableState::decode(&altered).unwrap().restore();
        let refused = refused.expect_err(reason).to_string();
        assert!(refused.contains(reason), "{refused}");
        assert!(capture().unwrap() == state, "{reason}: the session changed");
    }
    // The last word's presence byte is checked while decoding.
    let mut damaged = state;
    damaged[last_word] = 2;
    assert!(matches!(
        LoadableState::decode(&damaged).err(),
        Some(SaveStateError::Malformed(_))
    ));
}

/// The digest two peers compare, after an authoritative input is installed.
fn with_peer_digest(check: impl FnOnce(&dyn Fn() -> fn64_runtime::SimulationStateDigest)) {
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    with_peer(Lane::Dynamic, &program, 0, check);
}

fn with_peer<R>(
    lane: Lane,
    program: &Program,
    entry: u32,
    check: impl FnOnce(&dyn Fn() -> fn64_runtime::SimulationStateDigest) -> R,
) -> R {
    use fn64_runtime::{
        bounded_input_loopback, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
        NetplaySessionId,
    };
    let setup = Setup {
        entry,
        ..Setup::default()
    };
    let _guest = Guest::boot(lane, program, &setup).unwrap();
    let session = NetplaySessionId::from_bytes([0x87; 16]);
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let first = ControllerPollOrdinal::new(0);
    let one = std::num::NonZeroUsize::new(1).unwrap();
    let (_ingress, source) = bounded_input_loopback(session, ports, one, first).unwrap();
    let _input =
        crate::AuthoritativeControllerInput::install(Box::new(source), session, ports, first)
            .unwrap();
    check(&|| crate::simulation_state_digest().unwrap())
}

/// Recordings pin the v2 digest for the same state. The post-IPL3 chip
/// defaults changed in #1157, so also recreate the original #1150 state.
#[test]
fn s2_a_block_clock_digest_keeps_its_value() {
    with_peer_digest(|digest| {
        select_clock(TimingRevision::Block);
        let hex = || {
            digest()
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        assert_eq!(
            hex(),
            "139567c8a698c0dab05bb6adae73a40fe171d1d5be3442c015bd21d5a974d6b3"
        );
        // Broadcast the old DELAY and RAS_INTERVAL to all four chips.
        assert!(crate::pi::write_raw_mmio_word(
            0xffff_ffff_a3f8_0008,
            0x1808_1808
        ));
        assert!(crate::pi::write_raw_mmio_word(0xffff_ffff_a3f8_0018, 0));
        assert_eq!(
            hex(),
            "c51b953a9f16bad5166c050dfcf7cab00f445fa8a13f75172fec1be332ba9d6a"
        );
    });
}

/// Peers whose next word would cost differently are not in the same state.
#[test]
fn s2_peers_compare_the_last_word_and_the_cache_tags() {
    with_peer_digest(|digest| {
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
    });
}

/// Two peers that stop inside a step compare where they stand in it.
#[test]
fn s6_peers_compare_an_open_step() {
    use crate::save_state::{leave_open, open_step, OpenSlot, OpenStep};
    const AT: u64 = GuestPc::new(PC).sign_extended();
    let open_slot = |pc, target, annulled| OpenSlot {
        pc,
        target,
        annulled,
    };
    // The same jump at the same cycle, to a target only the registers hold.
    let program = stepped_words(&[
        0x3408_2020, // ori t0,zero,0x2020
        0x1000_0004, // b +4
        0,
        0x3408_2024, // ori t0,zero,0x2024
        0x1000_0001, // b +1
        0,
        0x0100_0008, // jr t0
        0,
    ]);
    let slot_of_jump = |entry| {
        with_peer(Lane::Stepped, &program, entry, |digest| {
            while open_step().is_none_or(|step| step.pc != AT + 4 * 6) {
                assert!(crate::sim_time() < 100 && crate::run_one_step());
            }
            (crate::sim_time(), digest())
        })
    };
    let (one, same, other) = (slot_of_jump(0), slot_of_jump(0), slot_of_jump(3));
    assert_eq!(one, same);
    assert_eq!(one.0, other.0);
    assert_ne!(one.1, other.1);

    // A multiply waits before it runs, a jump before its slot does.
    for (words, ran, slot) in [
        ([0x18, 0], false, None),
        ([0x0100_0008, 0], true, Some(open_slot(AT + 4, 0, false))),
    ] {
        let _guest = Guest::boot(Lane::Stepped, &stepped_words(&words), &Setup::default());
        while open_step().is_none() {
            assert!(crate::sim_time() < 100 && crate::run_one_step());
        }
        assert_eq!(open_step(), Some(OpenStep { pc: AT, ran, slot }));
    }

    with_peer_digest(|digest| {
        let at = |step| {
            let mut seen = None;
            leave_open(step, || seen = Some(digest()));
            seen.unwrap()
        };
        let step = |pc, ran, slot| OpenStep { pc, ran, slot };
        let mut seen = vec![
            digest(),
            at(step(AT, false, None)),
            at(step(AT + 4, false, None)),
            at(step(AT, true, None)),
            at(step(AT, true, Some(open_slot(AT + 4, AT, false)))),
            at(step(AT, true, Some(open_slot(AT + 4, AT, true)))),
            at(step(AT, true, Some(open_slot(AT + 4, AT + 4, false)))),
            // A branch in the slot of another has its own at that one's target.
            at(step(AT, true, Some(open_slot(AT + 8, AT, false)))),
        ];
        assert_eq!(digest(), seen[0], "the step is over");
        seen.sort_by_key(|digest| *digest.as_bytes());
        seen.dedup();
        assert_eq!(seen.len(), 8);
    });
}
