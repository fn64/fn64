//! Faults injected exactly between a restore and its save files, and what the
//! player is told about them.

use super::*;

/// The process stops after the restore, before either save file is confirmed.
pub(super) struct StopsBeforePersist(pub(super) PlayerSaveFiles);

impl SaveFiles for StopsBeforePersist {
    type Error = io::Error;

    fn back_up(&mut self, next: &LoadableState) -> io::Result<()> {
        self.0.back_up(next)
    }

    fn persist(&mut self, _: &InGameSaves) -> io::Result<()> {
        std::panic::resume_unwind(Box::new("stopped"))
    }
}

/// `true` if an Undo ran up to the restore and stopped there.
pub(super) fn undo_and_stop(states: &mut SaveStates) -> bool {
    let files = StopsBeforePersist(states.player_save_files());
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = states.undo.undo_load(SlotMeta::default(), files);
    }))
    .is_err()
}

#[test]
fn a_stop_before_the_save_files_are_confirmed_keeps_the_restored_entry() {
    const NEWEST: InGameSave = (*b"BESTsave", 2);
    on_shell_session_thread(|| {
        for redo in [false, true] {
            let mut rig = Rig::new(0xb0 + u8::from(redo));
            let mut states = rig.open();
            rig.save_in_game((*b"slotAAAA", 1));
            states.save(StateSlot::One, None);
            states.finish();
            if redo {
                rig.save_in_game((*b"earlier!", 3));
                assert!(states.load(StateSlot::One, None));
                rig.save_in_game(NEWEST);
                assert!(states.undo_load(None));
                let files = StopsBeforePersist(states.player_save_files());
                let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = states.undo.redo_load(SlotMeta::default(), files);
                }));
                assert!(stopped.is_err());
            } else {
                rig.save_in_game(NEWEST);
                assert!(states.load(StateSlot::One, None));
                assert!(undo_and_stop(&mut states));
            }
            let mut states = rig.restart(states);
            assert_ne!(rig.save_on_disk(), NEWEST, "the stop left the old Pak file");
            assert!(if redo {
                states.redo_load(None)
            } else {
                states.undo_load(None)
            });
            assert_eq!(rig.save_on_disk(), NEWEST, "redo={redo}");
        }
    });
}

/// A save file that does not hold the restored bytes keeps the entry, and the
/// player is told instead of seeing plain success.
#[test]
fn a_restore_that_misses_the_save_file_is_reported_and_keeps_the_entry() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xb2);
        let mut states = rig.open();
        rig.save_in_game((*b"slotAAAA", 1));
        states.save(StateSlot::One, None);
        states.finish();
        rig.save_in_game((*b"BESTsave", 2));
        assert!(states.load(StateSlot::One, None));
        while states.board().take_notice().is_some() {}

        let kept = rig.history_files();
        states.cartridge_save = rig.save.with_extension("elsewhere");
        assert!(states.undo_load(None), "the session itself was restored");
        let board = states.board();
        let told = |done: &str| {
            let expected = format!("{done}, but its in-game save isn't in your save files yet.");
            assert_eq!(board.snapshot().warnings[&Warning::LoadNotStored], expected);
            assert_eq!(board.take_notice(), None);
        };
        told("Undid load");
        assert!(rig.history_files().is_superset(&kept));

        assert!(states.redo_load(None));
        told("Redid load");
        assert!(states.load(StateSlot::One, None));
        told("Loaded Slot 1");

        // It is looked at again now and then, and gone once the files have it.
        for _ in 0..3 * STORED_CHECK_FIELDS {
            states.poll();
        }
        told("Loaded Slot 1");
        states.cartridge_save = rig.save.clone();
        for _ in 0..STORED_CHECK_FIELDS {
            states.poll();
        }
        assert!(!board.has_warning(Warning::LoadNotStored));
        let notice = board.take_notice().expect("notice");
        assert_eq!(
            (notice.text.as_str(), notice.failed),
            ("Your in-game save is in your save files now.", false)
        );
    });
}
