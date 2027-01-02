//! Per-game save-state locking when two copies of fn64 share one profile.

use super::*;

/// The first copy writes; a second copy of the SAME game gets save states
/// disabled with a clear plain-English explanation until the first one exits,
/// while a copy of a DIFFERENT game on the same profile saves normally.
#[test]
fn one_copy_per_game_within_a_profile_gets_save_states() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xc0);
        let states_dir = rig._dir.path().join("states");
        let open = |tag: u8| {
            let lock = StatesLock::acquire(&states_dir, [tag; 32])
                .map_err(|error| locked_out(&error))?;
            let pak = Rc::downgrade(&rig.pak);
            Ok::<_, String>(SaveStates::open(lock, rig.save.clone(), pak))
        };
        let mut first = open(rig.tag).expect("first copy");
        rig.save_in_game((*b"slotAAAA", 1));
        v26::start_video();
        v26::field();
        assert_eq!(fn64_abi::save_state::clean_frame_blocker(), None);
        first.save(StateSlot::One, None);
        first.finish();
        rig.save_in_game((*b"BESTsave", 2));
        v26::field();
        assert!(first.load(StateSlot::One, None));

        // Second copy of the SAME game is locked out with a clear explanation.
        let Err(reason) = open(rig.tag) else {
            panic!("a second copy of the same game may write save states");
        };
        assert_eq!(
            reason,
            "Another fn64 window is already running this game — Load, Undo, Redo and slot saves \
             are disabled here to protect your progress. Close the other window and start this \
             game again to use them."
        );

        // A DIFFERENT game on the SAME profile acquires its own lock and saves
        // cleanly without blocking or interfering with the first game.
        let other_tag = 0xc1;
        let mut other = open(other_tag).expect("different game on same profile");
        v26::field();
        other.save(StateSlot::One, None);
        other.finish();
        assert!(
            other.board().snapshot().slots[StateSlot::One.index()].is_some(),
            "second game must save its own slot while first game is running"
        );
        drop(other);

        // Dropping the first copy releases its OS lock immediately.
        drop(first);
        let mut second = open(rig.tag).expect("after the first copy closed");
        v26::field();
        assert!(second.undo_load(None));
        assert_eq!(rig.save_on_disk(), (*b"BESTsave", 2));
        v26::field();
        assert!(second.redo_load(None));
        assert_eq!(rig.save_on_disk(), (*b"slotAAAA", 1));
    });
}

#[test]
fn a_refused_action_gives_the_reason_and_frees_the_buttons() {
    let board = SaveStateBoard::unavailable("Another fn64 window is already running this game.");
    assert!(board.try_begin_transition(None));
    board.refuse("undo load");
    assert_eq!(
        board.take_notice(),
        Some(Notice {
            text: "Couldn't undo load. Another fn64 window is already running this game."
                .to_owned(),
            failed: true,
        })
    );
    assert!(board.try_begin_transition(None));
}
