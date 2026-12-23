//! A second copy of fn64 on the same profile.

use super::*;

/// The first copy writes; the second gets a reason instead of `SaveStates`, for
/// this game and any other, until the first one is gone.
#[test]
fn only_one_copy_per_profile_gets_save_states() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xc0);
        let states_dir = rig._dir.path().join("states");
        let open = |tag: u8| {
            let lock = StatesLock::acquire(&states_dir).map_err(|error| locked_out(&error))?;
            let pak = Rc::downgrade(&rig.pak);
            Ok::<_, String>(SaveStates::open(lock, [tag; 32], rig.save.clone(), pak))
        };
        let mut first = open(rig.tag).expect("first copy");
        rig.save_in_game((*b"slotAAAA", 1));
        first.save(StateSlot::One, None);
        first.finish();
        rig.save_in_game((*b"BESTsave", 2));
        assert!(first.load(StateSlot::One, None));

        for tag in [rig.tag, 0xc1] {
            let Err(reason) = open(tag) else {
                panic!("a second copy may write save states");
            };
            assert_eq!(
                reason,
                "Another copy of fn64 is using this profile, so Load, Undo, Redo and slot \
                 saves are off in this one. To use them here, close the other copy and start \
                 this game again."
            );
        }

        drop(first);
        let mut second = open(rig.tag).expect("after the first copy closed");
        assert!(second.undo_load(None));
        assert_eq!(rig.save_on_disk(), (*b"BESTsave", 2));
    });
}

#[test]
fn a_refused_action_gives_the_reason_and_frees_the_buttons() {
    let board = SaveStateBoard::unavailable("Another copy is using this profile.");
    assert!(board.try_begin_transition(None));
    board.refuse("undo load");
    assert_eq!(
        board.take_notice(),
        Some(Notice {
            text: "Couldn't undo load. Another copy is using this profile.".to_owned(),
            failed: true,
        })
    );
    assert!(board.try_begin_transition(None));
}
