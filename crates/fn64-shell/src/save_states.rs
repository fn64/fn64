//! Save-state slots and Undo Load ring of the running game.
//!
//! The emulation thread owns the session, so it captures, restores, and runs
//! safety captures inside `restore_session`'s `before_apply` hook; the window
//! thread owns the keys, the drawer, live preview thumbnails, and the toast.
//! [`SaveStateBoard`] carries slot metadata, undo banner state, and notices
//! back to the window.

use crate::save_preview::Thumbnail;
use fn64_ui::couch::StateSlot;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardAvailability {
    Available,
    Unavailable(String),
}

impl Default for BoardAvailability {
    fn default() -> Self {
        Self::Unavailable("Save states are not available in this session.".to_owned())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardSlot {
    pub saved_at: SystemTime,
    pub play_time_secs: Option<u64>,
    pub thumbnail: Option<Thumbnail>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingSlotOp {
    Saving,
    Loading,
}

impl PendingSlotOp {
    pub const fn status_label(self) -> &'static str {
        match self {
            Self::Saving => "Saving…",
            Self::Loading => "Loading…",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardUndoBanner {
    pub label: String,
    pub busy: bool,
}

#[derive(Clone, Debug, Default)]
pub struct BoardSnapshot {
    pub availability: BoardAvailability,
    pub slots: [Option<BoardSlot>; 4],
    pub pending_slot: Option<(StateSlot, PendingSlotOp)>,
    pub undo_banner: Option<BoardUndoBanner>,
    pub undo_depth: usize,
    pub live_play_time_secs: Option<u64>,
}

#[derive(Debug, Default)]
struct BoardState {
    snapshot: BoardSnapshot,
    notices: VecDeque<Notice>,
}

/// Slot metadata, undo state, and notices written by the emulation thread and
/// read by the window. Locks are held for cheap copies (`Arc<[u8]>` thumbnails)
/// only.
#[derive(Clone, Debug, Default)]
pub struct SaveStateBoard(Arc<Mutex<BoardState>>);

impl SaveStateBoard {
    /// Construct a board for a lane that cannot support save states, carrying
    /// the exact reason shown in the drawer.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        let board = Self::default();
        board.set_unavailable(reason);
        board
    }

    fn lock(&self) -> MutexGuard<'_, BoardState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this session has save-state slots.
    #[cfg(test)]
    pub fn available(&self) -> bool {
        matches!(self.lock().snapshot.availability, BoardAvailability::Available)
    }

    pub fn snapshot(&self) -> BoardSnapshot {
        self.lock().snapshot.clone()
    }

    pub fn set_unavailable(&self, reason: impl Into<String>) {
        let mut board = self.lock();
        board.snapshot.availability = BoardAvailability::Unavailable(reason.into());
        board.snapshot.pending_slot = None;
        board.snapshot.undo_banner = None;
    }

    pub fn set_pending_slot(&self, pending: Option<(StateSlot, PendingSlotOp)>) {
        self.lock().snapshot.pending_slot = pending;
    }

    pub fn set_undo_busy(&self, busy: bool) {
        if let Some(banner) = &mut self.lock().snapshot.undo_banner {
            banner.busy = busy;
        }
    }

    pub fn take_notice(&self) -> Option<Notice> {
        self.lock().notices.pop_front()
    }

    pub fn post(&self, text: String, failed: bool) {
        println!("[fn64-shell] {text}");
        self.lock().notices.push_back(Notice { text, failed });
    }

    #[cfg(fn64_runtime_rom)]
    fn set_available_slots(&self, slots: [Option<BoardSlot>; 4], undo_depth: usize) {
        let mut board = self.lock();
        board.snapshot.availability = BoardAvailability::Available;
        board.snapshot.slots = slots;
        board.snapshot.undo_depth = undo_depth;
    }

    #[cfg(fn64_runtime_rom)]
    fn set_slot(&self, slot: StateSlot, info: Option<BoardSlot>) {
        self.lock().snapshot.slots[slot.index()] = info;
    }

    #[cfg(fn64_runtime_rom)]
    fn set_undo_state(&self, banner: Option<BoardUndoBanner>, depth: usize) {
        let mut board = self.lock();
        board.snapshot.undo_banner = banner;
        board.snapshot.undo_depth = depth;
    }

    #[cfg(fn64_runtime_rom)]
    fn set_live_play_time(&self, secs: u64) {
        self.lock().snapshot.live_play_time_secs = Some(secs);
    }

    #[cfg(test)]
    pub(crate) fn set_test_snapshot(&self, snapshot: BoardSnapshot) {
        self.lock().snapshot = snapshot;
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
        capture_session, write_atomically, LoadableState, SaveBlocker, SaveStateError, SlotMeta,
        StateFileError, StateSlots, UndoRing, MASTER_CLOCK_HZ,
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
        undo: UndoRing,
        cartridge_save: PathBuf,
        controller_pak: Weak<ControllerPakFile>,
        board: SaveStateBoard,
        /// Compression and the disk write of the last save.
        writer: Option<(StateSlot, BoardSlot, JoinHandle<Result<(), StateFileError>>)>,
        last_loaded_slot: Option<StateSlot>,
        last_action_was_undo: bool,
    }

    impl SaveStates {
        /// `cartridge_save` and `controller_pak` are the player's save files,
        /// backed up before a load replaces what they hold.
        pub fn new(
            slots: StateSlots,
            cartridge_save: PathBuf,
            controller_pak: Weak<ControllerPakFile>,
        ) -> Self {
            let undo = UndoRing::open(slots.undo_dir(), slots.rom_sha256());
            let board = SaveStateBoard::default();
            let initial_slots = metas_to_board_slots(slots.slot_metas());
            board.set_available_slots(initial_slots, undo.len());
            Self {
                slots,
                undo,
                cartridge_save,
                controller_pak,
                board,
                writer: None,
                last_loaded_slot: None,
                last_action_was_undo: false,
            }
        }

        pub fn board(&self) -> SaveStateBoard {
            self.board.clone()
        }

        /// After boot, surface any permanent lane blocker (host-kernel,
        /// unsupported peripheral) directly in the drawer.
        pub fn check_runtime_availability(&self) {
            if let Some(SaveBlocker::Unsupported(reason)) = fn64_abi::save_state::blocker() {
                self.board
                    .set_unavailable(format!("Save states are not available: {reason}."));
            }
        }

        /// Refresh the current session's guest play time shown above the cards.
        pub fn refresh_play_time(&self) {
            self.board
                .set_live_play_time(fn64_abi::sim_time() / MASTER_CLOCK_HZ);
        }

        /// Capture the session now and write it to `slot` in the background.
        pub fn save(&mut self, slot: StateSlot, thumbnail: Option<Thumbnail>) {
            self.finish();
            self.board
                .set_pending_slot(Some((slot, PendingSlotOp::Saving)));
            match capture_session() {
                Ok(payload) => {
                    let saved_at = SystemTime::now();
                    let play_time_secs = Some(fn64_abi::sim_time() / MASTER_CLOCK_HZ);
                    let meta = SlotMeta::from_system_time(
                        saved_at,
                        play_time_secs,
                        thumbnail.as_ref().map(Thumbnail::to_slot_thumbnail),
                    );
                    let board_slot = BoardSlot {
                        saved_at,
                        play_time_secs,
                        thumbnail,
                    };
                    let slots = self.slots.clone();
                    let write = move || slots.write_with_meta(session_slot(slot), &meta, &payload);
                    self.writer = Some((slot, board_slot, std::thread::spawn(write)));
                }
                Err(error) => {
                    self.board.set_pending_slot(None);
                    if let SaveStateError::Unsupported(reason) = error {
                        self.board
                            .set_unavailable(format!("Save states are not available: {reason}."));
                    }
                    self.report_failed("save", slot, &error);
                }
            }
        }

        /// Replace the session with `slot` after safety-capturing the current
        /// state into the undo ring. `true` if it was replaced.
        pub fn load(&mut self, slot: StateSlot, safety_thumbnail: Option<Thumbnail>) -> bool {
            self.finish();
            self.board
                .set_pending_slot(Some((slot, PendingSlotOp::Loading)));
            let loaded = self.try_load(slot, safety_thumbnail);
            self.board.set_pending_slot(None);
            match &loaded {
                Ok(()) => {
                    self.flush_pak_after_restore();
                    self.last_loaded_slot = Some(slot);
                    self.last_action_was_undo = false;
                    self.board.set_undo_state(
                        Some(BoardUndoBanner {
                            label: format!("Loaded slot {}", slot.label()),
                            busy: false,
                        }),
                        self.undo.len(),
                    );
                    self.refresh_play_time();
                    self.board.post(format!("Loaded {}", slot_name(slot)), false);
                }
                Err(error) => self.report_failed("load", slot, error.as_ref()),
            }
            loaded.is_ok()
        }

        /// Restore the newest safety snapshot from the undo ring, pushing the
        /// replaced state so Undo is itself undoable. `true` if restored.
        pub fn undo_load(&mut self, safety_thumbnail: Option<Thumbnail>) -> bool {
            self.finish();
            self.board.set_undo_busy(true);
            let undone = self.try_undo(safety_thumbnail);
            self.board.set_undo_busy(false);
            match &undone {
                Ok(()) => {
                    self.flush_pak_after_restore();
                    self.last_action_was_undo = !self.last_action_was_undo;
                    let label = if self.last_action_was_undo {
                        "Undid load".to_owned()
                    } else if let Some(slot) = self.last_loaded_slot {
                        format!("Loaded slot {}", slot.label())
                    } else {
                        "Restored state".to_owned()
                    };
                    self.board.set_undo_state(
                        Some(BoardUndoBanner { label, busy: false }),
                        self.undo.len(),
                    );
                    self.refresh_play_time();
                    self.board.post("Undid load".to_owned(), false);
                }
                Err(error) => {
                    self.board
                        .post(format!("Couldn't undo load: {error}"), true);
                }
            }
            undone.is_ok()
        }

        /// Report a finished background write. `true` if there was one.
        pub fn poll(&mut self) -> bool {
            let done = self
                .writer
                .as_ref()
                .is_some_and(|(_, _, writer)| writer.is_finished());
            if done {
                self.finish();
            }
            done
        }

        /// Wait for the background write, so no slot is read or replaced, and
        /// the process does not exit, before it is on disk.
        pub fn finish(&mut self) {
            let Some((slot, board_slot, writer)) = self.writer.take() else {
                return;
            };
            self.board.set_pending_slot(None);
            match writer.join() {
                Ok(Ok(())) => {
                    self.board.set_slot(slot, Some(board_slot));
                    // Clear the "Loaded slot N · Undo" banner on the next save.
                    self.last_loaded_slot = None;
                    self.last_action_was_undo = false;
                    self.board.set_undo_state(None, self.undo.len());
                    self.board.post(format!("Saved {}", slot_name(slot)), false);
                }
                Ok(Err(error)) => self.report_failed("save", slot, &error),
                Err(_) => self.report_failed("save", slot, &"the writer stopped"),
            }
        }

        fn try_load(
            &mut self,
            slot: StateSlot,
            safety_thumbnail: Option<Thumbnail>,
        ) -> Result<(), Box<dyn Error>> {
            let state = LoadableState::decode(&self.slots.read(session_slot(slot))?)?;
            let safety_meta = SlotMeta {
                saved_at_unix_ms: None,
                play_time_secs: None,
                thumbnail: safety_thumbnail.as_ref().map(Thumbnail::to_slot_thumbnail),
            };
            let cartridge_save = self.cartridge_save.clone();
            let controller_pak = self.controller_pak.clone();
            self.undo.load_with_undo(state, safety_meta, move |state| {
                before_apply_backup(&cartridge_save, &controller_pak, state)
            })?;
            Ok(())
        }

        fn try_undo(&mut self, safety_thumbnail: Option<Thumbnail>) -> Result<(), Box<dyn Error>> {
            let safety_meta = SlotMeta {
                saved_at_unix_ms: None,
                play_time_secs: None,
                thumbnail: safety_thumbnail.as_ref().map(Thumbnail::to_slot_thumbnail),
            };
            let cartridge_save = self.cartridge_save.clone();
            let controller_pak = self.controller_pak.clone();
            self.undo.undo_load(safety_meta, move |state| {
                before_apply_backup(&cartridge_save, &controller_pak, state)
            })?;
            Ok(())
        }

        /// Persist any Controller Pak bytes restored by `LoadableState::restore`
        /// so the `.p1.mpk` file on disk reflects the load/undo immediately.
        fn flush_pak_after_restore(&self) {
            if let Some(pak) = self.controller_pak.upgrade() {
                if let Err(error) = pak.flush_port_one() {
                    eprintln!("[fn64-shell] Controller Pak flush after restore failed: {error}");
                }
            }
        }

        fn report_failed(
            &self,
            verb: &str,
            slot: StateSlot,
            reason: &(impl std::fmt::Display + ?Sized),
        ) {
            self.board
                .post(format!("Couldn't {verb} {}: {reason}", slot_name(slot)), true);
        }
    }

    fn before_apply_backup(
        cartridge_save: &Path,
        controller_pak: &Weak<ControllerPakFile>,
        state: &LoadableState,
    ) -> io::Result<()> {
        fn64_abi::flush_save()?;
        back_up(cartridge_save, state.cartridge_save())?;
        if let Some(pak) = controller_pak.upgrade() {
            pak.flush_port_one()?;
            back_up(pak.path(), state.controller_pak_image(0))?;
        }
        Ok(())
    }

    fn metas_to_board_slots(metas: [Option<SlotMeta>; 4]) -> [Option<BoardSlot>; 4] {
        metas.map(|meta| {
            let meta = meta?;
            Some(BoardSlot {
                saved_at: meta.saved_at().unwrap_or(SystemTime::UNIX_EPOCH),
                play_time_secs: meta.play_time_secs,
                thumbnail: meta.thumbnail.as_ref().map(Thumbnail::from_slot_thumbnail),
            })
        })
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
            states.save(StateSlot::One, None);
            assert!(board.take_notice().expect("notice").failed);
            assert!(!states.load(StateSlot::One, None));
            let notice = board.take_notice().expect("notice");
            assert_eq!(notice.text, "Couldn't load Slot 1: the slot is empty");
            slots
                .write(session_slot(StateSlot::One), b"garbage")
                .expect("write");
            assert!(!states.load(StateSlot::One, None));
            assert!(board.take_notice().expect("notice").failed);
            assert!(!states.undo_load(None));
            assert_eq!(
                board.take_notice().expect("undo notice").text,
                "Couldn't undo load: nothing to undo"
            );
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

    #[test]
    fn unavailable_board_carries_its_reason() {
        let board = SaveStateBoard::unavailable("Save states are disabled during netplay.");
        assert!(!board.available());
        assert_eq!(
            board.snapshot().availability,
            BoardAvailability::Unavailable("Save states are disabled during netplay.".to_owned())
        );
    }
}
