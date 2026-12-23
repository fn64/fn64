//! Ways a displaced in-game save was once lost: stopped restores, a disabled
//! Controller Pak, and history files that change, link, collide or do not fit.

use super::*;
use fn64_session::save_states::encode_file_with_meta;
use std::collections::BTreeSet;
use std::fs;

fn pair(value: u8) -> InGameSave {
    ([value; 8], value)
}

/// A history file of the live session after it saved `value` in-game.
fn file_with_save(rig: &Rig, value: u8) -> Vec<u8> {
    rig.save_in_game(pair(value));
    wrap(rig, &capture_session().expect("capture"))
}

fn wrap(rig: &Rig, payload: &[u8]) -> Vec<u8> {
    encode_file_with_meta(rig.slots.rom_sha256(), &SlotMeta::default(), payload)
}

fn undo_path(rig: &Rig, seq: u64) -> PathBuf {
    rig.slots.undo_dir().join(format!("undo-{seq}.fn64state"))
}

fn redo_path(rig: &Rig, seq: u64) -> PathBuf {
    rig.slots.undo_dir().join(format!("redo-{seq}.fn64state"))
}

fn put(rig: &Rig, seq: u64, value: u8) {
    write_atomically(&undo_path(rig, seq), &file_with_save(rig, value)).expect("write entry");
}

fn save_slot_one(rig: &Rig, states: &mut SaveStates, value: u8) {
    rig.save_in_game(pair(value));
    states.save(StateSlot::One, None);
    states.finish();
}

fn push_live(states: &mut SaveStates) {
    let live = capture_session().expect("capture");
    states
        .undo
        .push(SlotMeta::default(), &live)
        .expect("push live state");
}

fn live_save() -> InGameSave {
    save_in(&capture_session().expect("live"))
}

fn use_eeprom(rig: &Rig, save_type: fn64_runtime::SaveType) {
    let storage: Box<dyn fn64_runtime::SaveStorage> = match save_type {
        fn64_runtime::SaveType::Eeprom4k => Box::new(
            fn64_runtime::FileSaveStorage::open_for_device(&rig.save, save_type)
                .expect("open save"),
        ),
        other => Box::new(fn64_runtime::InMemorySaveStorage::for_device(other)),
    };
    fn64_abi::set_save(storage);
}

/// Every in-game save a press of the buttons brings back, starting from now.
fn walk(states: &mut SaveStates) -> BTreeSet<InGameSave> {
    let mut reached = BTreeSet::from([live_save()]);
    while states.undo.has_redo() && states.redo_load(None) {
        reached.insert(live_save());
    }
    while !states.undo.is_empty() && states.undo_load(None) {
        reached.insert(live_save());
    }
    reached
}

fn notices(states: &SaveStates) -> Vec<Notice> {
    std::iter::from_fn(|| states.board().take_notice()).collect()
}

/// A stop right after an Undo or Redo restored a state must not find its
/// Controller Pak nowhere: its history file is gone by then.
#[test]
fn a_stop_right_after_undo_or_redo_keeps_the_restored_controller_pak() {
    on_shell_session_thread(|| {
        for redo in [false, true] {
            let mut rig = Rig::new(0xa0 + u8::from(redo));
            let mut states = rig.open();
            save_slot_one(&rig, &mut states, 1);
            rig.save_in_game(pair(2));
            assert!(states.load(StateSlot::One, None));
            let expected = if redo {
                assert!(states.undo_load(None));
                states.try_redo(None).expect("redo");
                pair(1)
            } else {
                states.try_undo(None).expect("undo");
                pair(2)
            };
            // Nothing else runs in the process that stops here.
            assert_eq!(rig.save_on_disk(), expected, "redo={redo}");
            let _states = rig.restart(states);
            assert_eq!(live_save(), expected, "redo={redo}");
        }
    });
}

/// With the Controller Pak turned off a restored Pak has no file, so its
/// history entry must stay for a run that has one.
#[test]
fn undo_without_a_controller_pak_file_keeps_the_paks_it_could_not_save() {
    on_shell_session_thread(|| {
        let mut rig = Rig::new(0xa2);
        let mut states = rig.open();
        save_slot_one(&rig, &mut states, 1);
        rig.save_in_game(pair(2));
        assert!(states.load(StateSlot::One, None));
        rig.save_in_game(pair(3));
        assert!(states.load(StateSlot::One, None));

        let mut states = restart_without_pak(&rig, states);
        let mut told = Vec::new();
        for value in [3, 2] {
            notices(&states);
            assert!(states.undo_load(None));
            assert_eq!(live_save(), pair(value));
            told.push(notices(&states).pop().expect("notice"));
        }

        let mut states = rig.restart(states);
        let reached = walk(&mut states);
        assert!(
            reached.is_superset(&BTreeSet::from([pair(2), pair(3)])),
            "{reached:?}"
        );
        for notice in told {
            assert!(
                notice.failed && notice.text.contains("Controller Pak is turned off"),
                "{}",
                notice.text
            );
        }
    });
}

/// A state captured without a Controller Pak says nothing about the one that is
/// mounted now, so the current Pak save stays.
#[test]
fn a_restored_state_without_a_controller_pak_keeps_the_current_one() {
    on_shell_session_thread(|| {
        let mut rig = Rig::new(0xa3);
        let mut states = rig.open();
        save_slot_one(&rig, &mut states, 1);
        let mut states = restart_without_pak(&rig, states);
        assert!(states.load(StateSlot::One, None));

        let mut states = rig.restart(states);
        rig.save_in_game(pair(4));
        assert!(states.undo_load(None));
        assert_eq!(live_save().1, 4);
        assert_eq!(rig.save_on_disk().1, 4);
        assert!(states.redo_load(None), "{:?}", notices(&states));
        assert_eq!(live_save(), pair(4));
    });
}

/// A comparison made earlier says nothing about a file replaced since.
#[test]
fn a_replaced_history_file_is_not_a_copy_of_what_it_held_before() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xa4);
        for seq in 1..=9 {
            put(&rig, seq, if seq == 9 { 2 } else { seq as u8 });
        }
        let mut states = rig.open();
        assert_eq!(states.undo.len(), 9);
        put(&rig, 9, 99);
        push_live(&mut states);
        assert_eq!(rig.history_file_save(&undo_path(&rig, 2)), pair(2));

        // The same for a copy this run stored and already compared. A foreign
        // file with the same save is no proof either: it may not load here.
        for replacement in [99, 2] {
            let rig = Rig::new(0xa5);
            let mut states = rig.open();
            for value in [1, 2, 3, 4, 5, 6, 7, 8, 2] {
                rig.save_in_game(pair(value));
                push_live(&mut states);
            }
            assert_eq!(states.undo.len(), 9);
            put(&rig, 9, replacement);
            rig.save_in_game(pair(50));
            push_live(&mut states);
            assert_eq!(rig.history_file_save(&undo_path(&rig, 2)), pair(2));
        }
    });
}

#[cfg(unix)]
#[test]
fn a_link_is_neither_a_history_entry_nor_a_copy() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xa6);
        for seq in 1..=8 {
            put(&rig, seq, seq as u8);
        }
        std::os::unix::fs::symlink(undo_path(&rig, 1), undo_path(&rig, 9)).expect("symlink");
        let mut states = rig.open();
        assert_eq!(rig.history_file_save(&undo_path(&rig, 1)), pair(1));
        assert_eq!(states.undo.len(), 8);
        rig.save_in_game(pair(50));
        push_live(&mut states);
        assert_eq!(rig.history_file_save(&undo_path(&rig, 1)), pair(1));
        rig.save_in_game(pair(1));
        push_live(&mut states);
        assert!(undo_path(&rig, 9).symlink_metadata().is_ok());
        let states = rig.open();
        let held: BTreeSet<InGameSave> = states
            .undo
            .entries()
            .map(|entry| rig.history_file_save(&undo_path(&rig, entry.seq)))
            .collect();
        assert!(held.is_superset(&(1..=8).map(pair).collect()), "{held:?}");
    });
}

#[cfg(unix)]
#[test]
fn a_leftover_staging_link_is_not_written_through() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xa7);
        put(&rig, 1, 1);
        let mut states = rig.open();
        let staging = rig
            .slots
            .undo_dir()
            .join(format!("undo-2.fn64state.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(undo_path(&rig, 1), &staging).expect("symlink");
        rig.save_in_game(pair(2));
        push_live(&mut states);
        assert_eq!(rig.history_file_save(&undo_path(&rig, 1)), pair(1));
        assert_eq!(rig.history_file_save(&undo_path(&rig, 2)), pair(2));
    });
}

/// A file that appears under a number a `Load` was about to use stays, and so
/// does the undone state that was to move there.
#[test]
fn a_file_that_appears_during_a_load_is_not_replaced() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xa8);
        let mut states = rig.open();
        save_slot_one(&rig, &mut states, 1);
        rig.save_in_game(pair(2));
        assert!(states.load(StateSlot::One, None));
        rig.save_in_game(pair(3));
        assert!(states.undo_load(None));
        let late = undo_path(&rig, 3);
        let target = states
            .slots
            .read(session_slot(StateSlot::One))
            .expect("slot");
        let target = LoadableState::decode(&target).expect("decode");
        states
            .undo
            .load_with_undo(target, SlotMeta::default(), |_| {
                fs::write(&late, b"unreadable")
            })
            .expect("load");
        assert_eq!(fs::read(&late).expect("late file"), b"unreadable");
        let mut states = rig.open();
        let reached = walk(&mut states);
        assert!(
            reached.is_superset(&BTreeSet::from([pair(2), pair(3)])),
            "{reached:?}"
        );
    });
}

/// A snapshot for another save chip is passed over, not in the way, and is
/// back for a session that fits it.
#[test]
fn undo_passes_a_snapshot_this_session_cannot_take() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xa9);
        put(&rig, 1, 1);
        rig.save_in_game(pair(2));
        use_eeprom(&rig, fn64_runtime::SaveType::Eeprom16k);
        push_live(&mut rig.open());
        let other_chip = fs::read(undo_path(&rig, 2)).expect("16K entry");
        use_eeprom(&rig, fn64_runtime::SaveType::Eeprom4k);

        let mut states = rig.open();
        assert_eq!(states.undo.len(), 2);
        assert!(states.undo_load(None));
        assert_eq!(rig.save_on_disk(), pair(1));
        let notice = notices(&states).pop().expect("notice");
        assert!(
            notice.failed && notice.text.contains("Skipped 1 undo snapshot"),
            "{}",
            notice.text
        );
        assert_eq!(fs::read(undo_path(&rig, 2)).expect("16K entry"), other_chip);

        // Only the one that does not fit is left: the button stops offering it.
        let mut states = rig.open();
        assert_eq!(states.board().snapshot().undo_depth, 1);
        assert!(!states.undo_load(None));
        let snap = states.board().snapshot();
        assert_eq!((snap.undo_depth, snap.redo_depth), (0, 1));
        let banner = snap.undo_banner.expect("redo is still offered");
        assert!(!banner.can_undo && banner.can_redo && !banner.busy);
        assert_eq!(fs::read(undo_path(&rig, 2)).expect("16K entry"), other_chip);
    });
}

/// A checksummed file that is not a session never counts, moves or offers a
/// button.
#[test]
fn a_file_that_is_not_a_session_is_no_history_entry() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xaa);
        let mut states = rig.open();
        save_slot_one(&rig, &mut states, 1);
        let foreign = wrap(&rig, b"not a session");
        write_atomically(&redo_path(&rig, 1), &foreign).expect("write");
        write_atomically(&undo_path(&rig, 2), &foreign).expect("write");
        let mut states = rig.open();
        assert!(states.board().snapshot().undo_banner.is_none());
        for _ in 0..10 {
            assert!(states.load(StateSlot::One, None));
        }
        for path in [redo_path(&rig, 1), undo_path(&rig, 2)] {
            assert_eq!(fs::read(&path).expect("foreign file"), foreign);
        }
    });
}

/// The same below a good undone state, where opening does not look yet: a
/// `Load` moves the good one and leaves the others under their names.
#[test]
fn a_load_moves_only_the_undone_states_it_can_read() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xaf);
        let mut states = rig.open();
        save_slot_one(&rig, &mut states, 1);
        let foreign = wrap(&rig, b"not a session");
        write_atomically(&redo_path(&rig, 1), &foreign).expect("write");
        write_atomically(&redo_path(&rig, 2), &file_with_save(&rig, 2)).expect("write");
        write_atomically(&redo_path(&rig, 3), &file_with_save(&rig, 3)).expect("write");
        let mut states = rig.open();
        fs::write(redo_path(&rig, 2), b"damaged since").expect("damage");
        assert!(states.load(StateSlot::One, None));
        assert_eq!((states.undo.len(), states.undo.redo_len()), (2, 0));
        assert_eq!(fs::read(redo_path(&rig, 1)).expect("foreign file"), foreign);
        assert_eq!(
            fs::read(redo_path(&rig, 2)).expect("damaged file"),
            b"damaged since"
        );
        assert!(walk(&mut states).contains(&pair(3)));
    });
}

/// A damaged file takes no place among the newest 8.
#[test]
fn a_damaged_file_does_not_push_out_a_usable_entry() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xab);
        for seq in 1..=8 {
            put(&rig, seq, 1);
        }
        let mut states = rig.open();
        fs::write(undo_path(&rig, 8), b"x").expect("damage");
        push_live(&mut states);
        assert_eq!(states.undo.len(), 8);
        assert_eq!(rig.open().undo.len(), 8);
        assert_eq!(fs::read(undo_path(&rig, 8)).expect("damaged"), b"x");
    });
}

/// Whatever sits at the highest number, history below it keeps working and
/// keeps its order.
#[test]
fn a_file_at_the_highest_number_does_not_stop_history() {
    const HIGHEST: u64 = u64::MAX / 2;
    on_shell_session_thread(|| {
        for kind in ["damaged", "not a session", "readable"] {
            let rig = Rig::new(0xac);
            let mut states = rig.open();
            save_slot_one(&rig, &mut states, 9);
            put(&rig, 1, 1);
            let highest = if kind == "readable" {
                put(&rig, 5, 5);
                let bytes = file_with_save(&rig, 6);
                write_atomically(&undo_path(&rig, HIGHEST), &bytes).expect("write");
                None
            } else {
                let bytes = match kind {
                    "damaged" => b"damaged".to_vec(),
                    _ => wrap(&rig, b"not a session"),
                };
                fs::write(redo_path(&rig, HIGHEST), &bytes).expect("write");
                Some(bytes)
            };
            rig.save_in_game(pair(2));
            let mut states = rig.open();
            assert!(states.load(StateSlot::One, None), "{kind}");
            let mut states = rig.open();
            let expected: &[u8] = if kind == "readable" {
                &[2, 6, 5, 1]
            } else {
                &[2, 1]
            };
            for value in expected {
                assert!(states.undo_load(None), "{kind}");
                assert_eq!(rig.save_on_disk(), pair(*value), "{kind}");
            }
            if let Some(bytes) = highest {
                let path = redo_path(&rig, HIGHEST);
                assert_eq!(fs::read(path).expect("left in place"), bytes, "{kind}");
            }
        }
    });
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_and_a_read_only_directory_lose_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let set_mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    };
    on_shell_session_thread(move || {
        let rig = Rig::new(0xad);
        put(&rig, 1, 1);
        put(&rig, 2, 2);
        let mut states = rig.open();
        save_slot_one(&rig, &mut states, 3);
        set_mode(&undo_path(&rig, 2), 0o000);
        set_mode(&undo_path(&rig, 1), 0o444);
        set_mode(&rig.slots.undo_dir(), 0o555);
        assert!(!states.undo_load(None));
        assert_eq!(rig.save_on_disk(), pair(3));
        set_mode(&rig.slots.undo_dir(), 0o755);
        assert!(states.undo_load(None));
        assert_eq!(rig.save_on_disk(), pair(1));
        assert!(undo_path(&rig, 2).exists());
        assert!(!undo_path(&rig, 1).exists());
    });
}

/// A stop between the renames of a `Load` leaves undone states on both stacks.
#[test]
fn a_stop_between_renames_keeps_every_save_reachable() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0xae);
        let mut states = rig.open();
        save_slot_one(&rig, &mut states, 1);
        for value in 2..=4 {
            rig.save_in_game(pair(value));
            assert!(states.load(StateSlot::One, None));
        }
        for _ in 0..3 {
            assert!(states.undo_load(None));
        }
        let top = states.undo.redo_entries().next_back().expect("redo").seq;
        let live = wrap(&rig, &capture_session().expect("live"));
        write_atomically(&undo_path(&rig, top + 4), &live).expect("write");
        // One entry fully renamed, the next one linked under both names.
        fs::rename(redo_path(&rig, top), undo_path(&rig, top + 1)).expect("rename");
        fs::hard_link(redo_path(&rig, top - 1), undo_path(&rig, top + 2)).expect("link");
        let mut states = rig.open();
        assert_eq!((states.undo.len(), states.undo.redo_len()), (3, 2));
        assert_eq!(walk(&mut states), (1..=4).map(pair).collect());
    });
}

/// States from before a format change stay on disk, are explained, and are not
/// in the way of the ones this version made.
#[test]
fn entries_from_another_version_are_kept_explained_and_passed_over() {
    let older = |mut file: Vec<u8>| {
        file[8..12].copy_from_slice(&1u32.to_le_bytes());
        file
    };
    on_shell_session_thread(move || {
        let rig = Rig::new(0xb8);
        put(&rig, 1, 1);
        let kept = [
            (undo_path(&rig, 2), older(file_with_save(&rig, 2))),
            (undo_path(&rig, 3), older(file_with_save(&rig, 3))),
            (redo_path(&rig, 4), older(file_with_save(&rig, 4))),
        ];
        let slot = fn64_session::save_states::StateSlot::One;
        for (path, file) in kept
            .iter()
            .chain([&(rig.slots.path(slot), older(file_with_save(&rig, 5)))])
        {
            write_atomically(path, file).expect("write");
        }

        let mut states = rig.open();
        let snap = states.board().snapshot();
        assert_eq!((snap.undo_depth, snap.redo_depth), (1, 0));
        assert_eq!(
            snap.history_note.as_deref(),
            Some(
                "3 Undo/Redo steps were made by another version of fn64 and can't load here. \
                 They're still on disk."
            )
        );
        assert!(!snap.slots[0].as_ref().expect("slot 1").loadable);
        assert!(!states.load(StateSlot::One, None));
        let notice = notices(&states).pop().expect("notice");
        assert!(
            notice
                .text
                .starts_with("Couldn't load Slot 1: an older version of fn64 made this save state"),
            "{}",
            notice.text
        );

        assert!(states.undo_load(None));
        assert_eq!(rig.save_on_disk(), pair(1));
        assert!(states.redo_load(None));
        save_slot_one(&rig, &mut states, 6);
        for _ in 0..10 {
            assert!(states.load(StateSlot::One, None));
        }

        // One that changes to the other version while the game runs is not
        // called damaged.
        let newest = states.undo.newest().expect("undo").seq;
        let file = older(fs::read(undo_path(&rig, newest)).expect("newest"));
        fs::write(undo_path(&rig, newest), &file).expect("write");
        notices(&states);
        assert!(states.undo_load(None));
        let notice = notices(&states).pop().expect("notice");
        assert!(
            notice.text.contains("can't load with this version"),
            "{}",
            notice.text
        );
        for (path, file) in kept.iter().chain([&(undo_path(&rig, newest), file)]) {
            assert_eq!(&fs::read(path).expect("kept file"), file);
        }
    });
}

/// A match never creates `SaveStates`. Even if one existed, the running match
/// refuses every way to replace the session, and history is untouched.
#[test]
fn a_running_match_refuses_load_undo_and_redo() {
    struct NoInput;
    impl fn64_runtime::ControllerInputSource for NoInput {
        fn take_for_poll(
            &mut self,
            _: fn64_runtime::InputPollRequest,
        ) -> Result<fn64_runtime::InputBundle, fn64_runtime::InputSourceError> {
            unreachable!("the guest never polls here")
        }
    }
    on_shell_session_thread(|| {
        let rig = Rig::new(0xb9);
        let mut states = rig.open();
        save_slot_one(&rig, &mut states, 1);
        for value in [2, 3] {
            rig.save_in_game(pair(value));
            assert!(states.load(StateSlot::One, None));
        }
        assert!(states.undo_load(None));
        let (files, on_disk) = (rig.history_files(), rig.save_on_disk());
        let input = fn64_abi::AuthoritativeControllerInput::install(
            Box::new(NoInput),
            fn64_runtime::NetplaySessionId::from_bytes([1; 16]),
            fn64_runtime::ControllerPortSet::from_bits(1).expect("port 1"),
            fn64_runtime::ControllerPollOrdinal::ZERO,
        )
        .expect("start match input");
        notices(&states);
        assert!(!states.load(StateSlot::One, None));
        assert!(!states.undo_load(None));
        assert!(!states.redo_load(None));
        for notice in notices(&states) {
            assert!(
                notice.failed && notice.text.contains("a netplay session is running"),
                "{}",
                notice.text
            );
        }
        assert_eq!((rig.history_files(), rig.save_on_disk()), (files, on_disk));
        assert_eq!((states.undo.len(), states.undo.redo_len()), (1, 1));

        drop(input);
        assert!(states.undo_load(None));
        assert_eq!(rig.save_on_disk(), pair(2));
    });
}
