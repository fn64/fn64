//! Save-state slots of the running game.
//!
//! The emulation thread owns the session, so it captures and restores; the
//! window thread owns the keys, the drawer and the toast. [`SaveStateBoard`]
//! carries what the window shows back to it.

use fn64_ui::couch::StateSlot;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub failed: bool,
}

#[derive(Debug, Default)]
struct BoardState {
    available: bool,
    saved_at: [Option<SystemTime>; 4],
    notices: VecDeque<Notice>,
}

/// Slot times and results, written by the emulation thread and read by the
/// window. Locks are held for a copy only.
#[derive(Clone, Debug, Default)]
pub struct SaveStateBoard(Arc<Mutex<BoardState>>);

impl SaveStateBoard {
    fn lock(&self) -> MutexGuard<'_, BoardState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this session has slots at all.
    pub fn available(&self) -> bool {
        self.lock().available
    }

    pub fn saved_at(&self) -> [Option<SystemTime>; 4] {
        self.lock().saved_at
    }

    pub fn take_notice(&self) -> Option<Notice> {
        self.lock().notices.pop_front()
    }

    pub fn post(&self, text: String, failed: bool) {
        println!("[fn64-shell] {text}");
        self.lock().notices.push_back(Notice { text, failed });
    }

    #[cfg(fn64_runtime_rom)]
    fn set_saved_at(&self, saved_at: [Option<SystemTime>; 4]) {
        let mut board = self.lock();
        board.available = true;
        board.saved_at = saved_at;
    }
}

pub fn slot_name(slot: StateSlot) -> String {
    format!("Slot {}", slot.label())
}

/// How long ago a slot was saved, for the drawer.
pub fn age(saved_at: SystemTime, now: SystemTime) -> String {
    let minutes = now.duration_since(saved_at).unwrap_or(Duration::ZERO).as_secs() / 60;
    let (count, unit) = match minutes {
        0 => return "just now".to_owned(),
        1..=59 => (minutes, "min"),
        60..=1439 => (minutes / 60, "h"),
        1440..=2879 => return "yesterday".to_owned(),
        _ => (minutes / 1440, "days"),
    };
    format!("{count} {unit} ago")
}

#[cfg(fn64_runtime_rom)]
pub use session::SaveStates;

#[cfg(fn64_runtime_rom)]
mod session {
    use super::*;
    use crate::save_file::ControllerPakFile;
    use fn64_session::save_states::{
        capture_session, restore_session, write_atomically, LoadableState, StateFileError,
        StateSlots,
    };
    use std::error::Error;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::rc::Weak;
    use std::thread::JoinHandle;

    /// Suffix of the save files a load is about to replace.
    const BACKUP_SUFFIX: &str = ".pre-load.bak";

    /// The emulation thread's half: it must own the running session.
    pub struct SaveStates {
        slots: StateSlots,
        cartridge_save: PathBuf,
        controller_pak: Weak<ControllerPakFile>,
        board: SaveStateBoard,
        /// Compression and the disk write of the last save.
        writer: Option<(StateSlot, JoinHandle<Result<(), StateFileError>>)>,
    }

    impl SaveStates {
        /// `cartridge_save` and `controller_pak` are the player's save files,
        /// backed up before a load replaces what they hold.
        pub fn new(
            slots: StateSlots,
            cartridge_save: PathBuf,
            controller_pak: Weak<ControllerPakFile>,
        ) -> Self {
            let board = SaveStateBoard::default();
            board.set_saved_at(slots.saved_at());
            Self { slots, cartridge_save, controller_pak, board, writer: None }
        }

        pub fn board(&self) -> SaveStateBoard {
            self.board.clone()
        }

        /// Capture the session now and write it to `slot` in the background.
        pub fn save(&mut self, slot: StateSlot) {
            self.finish();
            match capture_session() {
                Ok(payload) => {
                    let slots = self.slots.clone();
                    let write = move || slots.write(session_slot(slot), &payload);
                    self.writer = Some((slot, std::thread::spawn(write)));
                }
                Err(error) => self.report_failed("save", slot, &error),
            }
        }

        /// Replace the session with `slot`. `true` if it was replaced.
        pub fn load(&mut self, slot: StateSlot) -> bool {
            self.finish();
            let loaded = self.try_load(slot);
            match &loaded {
                Ok(()) => self.board.post(format!("Loaded {}", slot_name(slot)), false),
                Err(error) => self.report_failed("load", slot, error.as_ref()),
            }
            loaded.is_ok()
        }

        /// Report a finished background write. `true` if there was one.
        pub fn poll(&mut self) -> bool {
            let done = self.writer.as_ref().is_some_and(|(_, writer)| writer.is_finished());
            if done {
                self.finish();
            }
            done
        }

        /// Wait for the background write, so no slot is read or replaced, and
        /// the process does not exit, before it is on disk.
        pub fn finish(&mut self) {
            let Some((slot, writer)) = self.writer.take() else {
                return;
            };
            match writer.join() {
                Ok(Ok(())) => {
                    self.board.set_saved_at(self.slots.saved_at());
                    self.board.post(format!("Saved {}", slot_name(slot)), false);
                }
                Ok(Err(error)) => self.report_failed("save", slot, &error),
                Err(_) => self.report_failed("save", slot, &"the writer stopped"),
            }
        }

        fn try_load(&self, slot: StateSlot) -> Result<(), Box<dyn Error>> {
            let state = LoadableState::decode(&self.slots.read(session_slot(slot))?)?;
            restore_session(state, |state| {
                fn64_abi::flush_save()?;
                back_up(&self.cartridge_save, state.cartridge_save())?;
                if let Some(pak) = self.controller_pak.upgrade() {
                    pak.flush_port_one()?;
                    back_up(pak.path(), state.controller_pak_image(0))?;
                }
                Ok(())
            })
        }

        fn report_failed(&self, verb: &str, slot: StateSlot, reason: &(impl std::fmt::Display + ?Sized)) {
            self.board.post(format!("Couldn't {verb} {}: {reason}", slot_name(slot)), true);
        }
    }

    fn session_slot(slot: StateSlot) -> fn64_session::save_states::StateSlot {
        fn64_session::save_states::StateSlot::ALL[slot.index()]
    }

    /// Copy the player's save file aside if `replacement` differs from it.
    /// Loading twice in a row therefore keeps the first backup.
    fn back_up(file: &Path, replacement: Option<&[u8]>) -> io::Result<()> {
        let current = match std::fs::read(file) {
            Ok(current) => current,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if replacement.is_none_or(|replacement| replacement == current) {
            return Ok(());
        }
        let mut backup = file.as_os_str().to_owned();
        backup.push(BACKUP_SUFFIX);
        write_atomically(Path::new(&backup), &current)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_backup_is_taken_only_when_a_load_would_change_the_save() {
            let dir = tempfile::tempdir().expect("temp dir");
            let save = dir.path().join("game.sav");
            let backup = dir.path().join("game.sav.pre-load.bak");
            back_up(&save, Some(b"state")).expect("no save yet");
            assert!(!backup.exists());

            std::fs::write(&save, b"player").expect("write save");
            back_up(&save, Some(b"player")).expect("same bytes");
            back_up(&save, None).expect("the state holds no save");
            assert!(!backup.exists());
            back_up(&save, Some(b"state")).expect("different bytes");
            assert_eq!(std::fs::read(&backup).expect("backup"), b"player");

            // The load wrote its bytes; a second load keeps the real backup.
            std::fs::write(&save, b"state").expect("loaded save");
            back_up(&save, Some(b"state")).expect("second load");
            assert_eq!(std::fs::read(&backup).expect("backup"), b"player");
        }

        #[test]
        fn a_session_that_cannot_be_saved_reports_it_and_writes_nothing() {
            let dir = tempfile::tempdir().expect("temp dir");
            let slots = StateSlots::new(dir.path(), [1; 32]);
            let mut states = SaveStates::new(
                slots.clone(),
                dir.path().join("game.sav"),
                Weak::new(),
            );
            let board = states.board();
            // No guest was booted on this thread.
            states.save(StateSlot::One);
            assert!(board.take_notice().expect("notice").failed);
            assert!(!states.load(StateSlot::One));
            let notice = board.take_notice().expect("notice");
            assert_eq!(notice.text, "Couldn't load Slot 1: the slot is empty");
            slots.write(session_slot(StateSlot::One), b"garbage").expect("write");
            assert!(!states.load(StateSlot::One));
            assert!(board.take_notice().expect("notice").failed);
            assert_eq!(board.take_notice(), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_round_down_to_one_unit() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let ago = |seconds| age(now - Duration::from_secs(seconds), now);
        assert_eq!(ago(59), "just now");
        assert_eq!(ago(60), "1 min ago");
        assert_eq!(ago(3_599), "59 min ago");
        assert_eq!(ago(7_200), "2 h ago");
        assert_eq!(ago(86_400), "yesterday");
        assert_eq!(ago(3 * 86_400), "3 days ago");
        assert_eq!(age(now + Duration::from_secs(9), now), "just now");
    }
}
