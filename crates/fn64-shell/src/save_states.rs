//! Save-state slots and Undo / Redo Load history of the running game.
//!
//! The emulation thread owns the session, so it captures, restores, and runs
//! safety captures inside `restore_session`'s `before_apply` hook; the window
//! thread owns the keys, the drawer, live preview thumbnails, pending-action
//! gating, and the toast. [`SaveStateBoard`] carries slot metadata, undo/redo
//! banner state, and notices back to the window.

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
    pub loadable: bool,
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
    pub can_undo: bool,
    pub can_redo: bool,
    pub busy: bool,
}

#[derive(Clone, Debug, Default)]
pub struct BoardSnapshot {
    pub availability: BoardAvailability,
    pub slots: [Option<BoardSlot>; 4],
    pub pending_slot: Option<(StateSlot, PendingSlotOp)>,
    pub undo_banner: Option<BoardUndoBanner>,
    pub undo_depth: usize,
    pub redo_depth: usize,
    pub live_play_time_secs: Option<u64>,
}

#[derive(Debug, Default)]
struct BoardState {
    snapshot: BoardSnapshot,
    pending_transition: bool,
    notices: VecDeque<Notice>,
}

/// Slot metadata, undo/redo state, pending-transition gate, and notices
/// written by the emulation thread and read by the window. Locks are held for
/// cheap copies (`Arc<[u8]>` thumbnails) only.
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

    /// Claim the single in-flight Load / Undo / Redo transition slot. Returns
    /// `false` if another Load, Undo, or Redo is already pending so a double-
    /// click or repeated hotkey does only one transition.
    pub fn try_begin_transition(&self, loading_slot: Option<StateSlot>) -> bool {
        let mut board = self.lock();
        if board.pending_transition {
            return false;
        }
        board.pending_transition = true;
        if let Some(slot) = loading_slot {
            board.snapshot.pending_slot = Some((slot, PendingSlotOp::Loading));
        }
        if let Some(banner) = &mut board.snapshot.undo_banner {
            banner.busy = true;
        }
        true
    }

    /// Release the in-flight Load / Undo / Redo transition slot.
    pub fn finish_transition(&self) {
        let mut board = self.lock();
        board.pending_transition = false;
        if matches!(board.snapshot.pending_slot, Some((_, PendingSlotOp::Loading))) {
            board.snapshot.pending_slot = None;
        }
        if let Some(banner) = &mut board.snapshot.undo_banner {
            banner.busy = false;
        }
    }

    pub fn set_unavailable(&self, reason: impl Into<String>) {
        let mut board = self.lock();
        board.pending_transition = false;
        board.snapshot.availability = BoardAvailability::Unavailable(reason.into());
        board.snapshot.pending_slot = None;
        board.snapshot.undo_banner = None;
        board.snapshot.undo_depth = 0;
        board.snapshot.redo_depth = 0;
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
    fn set_available_slots(
        &self,
        slots: [Option<BoardSlot>; 4],
        undo_banner: Option<BoardUndoBanner>,
        undo_depth: usize,
        redo_depth: usize,
    ) {
        let mut board = self.lock();
        board.snapshot.availability = BoardAvailability::Available;
        board.snapshot.slots = slots;
        board.snapshot.undo_banner = undo_banner;
        board.snapshot.undo_depth = undo_depth;
        board.snapshot.redo_depth = redo_depth;
    }

    #[cfg(fn64_runtime_rom)]
    fn set_slot(&self, slot: StateSlot, info: Option<BoardSlot>) {
        self.lock().snapshot.slots[slot.index()] = info;
    }

    #[cfg(fn64_runtime_rom)]
    fn set_slot_loadable(&self, slot: StateSlot, loadable: bool) {
        if let Some(info) = &mut self.lock().snapshot.slots[slot.index()] {
            info.loadable = loadable;
        }
    }

    #[cfg(fn64_runtime_rom)]
    fn set_history_state(
        &self,
        banner: Option<BoardUndoBanner>,
        undo_depth: usize,
        redo_depth: usize,
    ) {
        let mut board = self.lock();
        board.snapshot.undo_banner = banner;
        board.snapshot.undo_depth = undo_depth;
        board.snapshot.redo_depth = redo_depth;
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
        SlotSummary, StateFileError, StateSlots, UndoOutcome, UndoRing, MASTER_CLOCK_HZ,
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
            let initial_slots = summaries_to_board_slots(slots.slot_summaries());
            let initial_banner = (!undo.is_empty() || undo.has_redo()).then(|| {
                let label = if !undo.is_empty() {
                    "Before your last load"
                } else {
                    "Back to pre-load state"
                };
                BoardUndoBanner {
                    label: label.to_owned(),
                    can_undo: !undo.is_empty(),
                    can_redo: undo.has_redo(),
                    busy: false,
                }
            });
            board.set_available_slots(initial_slots, initial_banner, undo.len(), undo.redo_len());
            Self {
                slots,
                undo,
                cartridge_save,
                controller_pak,
                board,
                writer: None,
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
                        loadable: true,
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
        /// state onto the undo stack. `true` if it was replaced.
        pub fn load(&mut self, slot: StateSlot, safety_thumbnail: Option<Thumbnail>) -> bool {
            self.finish();
            self.board
                .set_pending_slot(Some((slot, PendingSlotOp::Loading)));
            let loaded = self.try_load(slot, safety_thumbnail);
            self.board.finish_transition();
            match &loaded {
                Ok(()) => {
                    self.flush_pak_after_restore();
                    self.board.set_history_state(
                        Some(BoardUndoBanner {
                            label: format!("Loaded slot {}", slot.label()),
                            can_undo: !self.undo.is_empty(),
                            can_redo: self.undo.has_redo(),
                            busy: false,
                        }),
                        self.undo.len(),
                        self.undo.redo_len(),
                    );
                    self.refresh_play_time();
                    self.board.post(format!("Loaded {}", slot_name(slot)), false);
                }
                Err(error) => {
                    if is_unloadable_slot_error(error.as_ref()) {
                        self.board.set_slot_loadable(slot, false);
                    }
                    self.report_failed("load", slot, error.as_ref());
                }
            }
            loaded.is_ok()
        }

        /// Step back to the newest intact safety snapshot in the undo stack,
        /// saving the replaced state for Redo. `true` if restored.
        pub fn undo_load(&mut self, safety_thumbnail: Option<Thumbnail>) -> bool {
            self.finish();
            self.board.set_undo_busy(true);
            let undone = self.try_undo(safety_thumbnail);
            self.board.finish_transition();
            match undone {
                Ok(outcome) => {
                    self.flush_pak_after_restore();
                    let can_undo = !self.undo.is_empty();
                    let can_redo = self.undo.has_redo();
                    let label = if can_undo {
                        "Undid load".to_owned()
                    } else {
                        "Back to pre-load state".to_owned()
                    };
                    self.board.set_history_state(
                        Some(BoardUndoBanner {
                            label,
                            can_undo,
                            can_redo,
                            busy: false,
                        }),
                        self.undo.len(),
                        self.undo.redo_len(),
                    );
                    self.refresh_play_time();
                    if outcome.skipped_damaged > 0 {
                        let plural = if outcome.skipped_damaged == 1 { "" } else { "s" };
                        self.board.post(
                            format!(
                                "Skipped {} damaged undo snapshot{plural} (left on disk); restored an older state",
                                outcome.skipped_damaged
                            ),
                            true,
                        );
                    } else {
                        self.board.post("Undid load".to_owned(), false);
                    }
                    true
                }
                Err(error) => {
                    self.board
                        .post(format!("Couldn't undo load: {error}"), true);
                    false
                }
            }
        }

        /// Step forward to the newest intact snapshot in the redo stack,
        /// saving the replaced state back onto the undo stack. `true` if restored.
        pub fn redo_load(&mut self, safety_thumbnail: Option<Thumbnail>) -> bool {
            self.finish();
            self.board.set_undo_busy(true);
            let redone = self.try_redo(safety_thumbnail);
            self.board.finish_transition();
            match redone {
                Ok(outcome) => {
                    self.flush_pak_after_restore();
                    let can_undo = !self.undo.is_empty();
                    let can_redo = self.undo.has_redo();
                    self.board.set_history_state(
                        Some(BoardUndoBanner {
                            label: "Redid load".to_owned(),
                            can_undo,
                            can_redo,
                            busy: false,
                        }),
                        self.undo.len(),
                        self.undo.redo_len(),
                    );
                    self.refresh_play_time();
                    if outcome.skipped_damaged > 0 {
                        let plural = if outcome.skipped_damaged == 1 { "" } else { "s" };
                        self.board.post(
                            format!(
                                "Skipped {} damaged redo snapshot{plural} (left on disk); restored another state",
                                outcome.skipped_damaged
                            ),
                            true,
                        );
                    } else {
                        self.board.post("Redid load".to_owned(), false);
                    }
                    true
                }
                Err(error) => {
                    self.board
                        .post(format!("Couldn't redo load: {error}"), true);
                    false
                }
            }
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
                    // History may hold the player's only copy of an in-game
                    // save, so its buttons stay while there is any.
                    let can_undo = !self.undo.is_empty();
                    let can_redo = self.undo.has_redo();
                    let banner = (can_undo || can_redo).then(|| BoardUndoBanner {
                        label: format!("Saved slot {}", slot.label()),
                        can_undo,
                        can_redo,
                        busy: false,
                    });
                    self.board
                        .set_history_state(banner, self.undo.len(), self.undo.redo_len());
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

        fn try_undo(
            &mut self,
            safety_thumbnail: Option<Thumbnail>,
        ) -> Result<UndoOutcome, Box<dyn Error>> {
            let safety_meta = SlotMeta {
                saved_at_unix_ms: None,
                play_time_secs: None,
                thumbnail: safety_thumbnail.as_ref().map(Thumbnail::to_slot_thumbnail),
            };
            let cartridge_save = self.cartridge_save.clone();
            let controller_pak = self.controller_pak.clone();
            let outcome = self.undo.undo_load(safety_meta, move |state| {
                before_apply_backup(&cartridge_save, &controller_pak, state)
            })?;
            Ok(outcome)
        }

        fn try_redo(
            &mut self,
            safety_thumbnail: Option<Thumbnail>,
        ) -> Result<UndoOutcome, Box<dyn Error>> {
            let safety_meta = SlotMeta {
                saved_at_unix_ms: None,
                play_time_secs: None,
                thumbnail: safety_thumbnail.as_ref().map(Thumbnail::to_slot_thumbnail),
            };
            let cartridge_save = self.cartridge_save.clone();
            let controller_pak = self.controller_pak.clone();
            let outcome = self.undo.redo_load(safety_meta, move |state| {
                before_apply_backup(&cartridge_save, &controller_pak, state)
            })?;
            Ok(outcome)
        }

        /// Persist any Controller Pak bytes restored by `LoadableState::restore`
        /// so the `.p1.mpk` file on disk reflects the load/undo/redo immediately.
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

    fn is_unloadable_slot_error(error: &(dyn Error + 'static)) -> bool {
        if let Some(file_err) = error.downcast_ref::<StateFileError>() {
            return matches!(
                file_err,
                StateFileError::NotAState
                    | StateFileError::OtherFormat { .. }
                    | StateFileError::OtherRom
                    | StateFileError::Damaged
            );
        }
        if let Some(state_err) = error.downcast_ref::<SaveStateError>() {
            return matches!(
                state_err,
                SaveStateError::Malformed(_) | SaveStateError::Incompatible(_)
            );
        }
        if let Some(undo_err) = error.downcast_ref::<fn64_session::save_states::UndoLoadError<io::Error>>() {
            return matches!(
                undo_err,
                fn64_session::save_states::UndoLoadError::Restore(
                    SaveStateError::Malformed(_) | SaveStateError::Incompatible(_)
                )
            );
        }
        false
    }

    fn summaries_to_board_slots(summaries: [Option<SlotSummary>; 4]) -> [Option<BoardSlot>; 4] {
        summaries.map(|summary| {
            let summary = summary?;
            Some(BoardSlot {
                saved_at: summary.meta.saved_at().unwrap_or(SystemTime::UNIX_EPOCH),
                play_time_secs: summary.meta.play_time_secs,
                thumbnail: summary
                    .meta
                    .thumbnail
                    .as_ref()
                    .map(Thumbnail::from_slot_thumbnail),
                loadable: summary.loadable,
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
        use std::rc::Rc;

        /// Minimal synthetic GuestKernel cartridge: increments a counter word in
        /// RDRAM in a tight loop so every step mutates live CPU/RDRAM state
        /// without needing a GPU adapter or any ROM content.
        fn synthetic_shell_kernel() -> fn64_session::PreparedRom {
            const ENTRY: u32 = 0x8000_0400;
            const ROM_START: u32 = 0x1000;
            const BANK_LEN: u32 = 0x1000;
            let mut rom = vec![0u8; (ROM_START + BANK_LEN) as usize];
            rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
            rom[8..12].copy_from_slice(&ENTRY.to_be_bytes());
            rom[0x3b..0x3f].copy_from_slice(b"NTSE");
            // lui t0, 0x8010; addiu t1, zero, 0; loop: addiu t1, t1, 1; sw t1, 0(t0); j loop; nop
            let loop_va = ENTRY + 8;
            let words: [u32; 6] = [
                15 << 26 | 8 << 16 | 0x8010,              // lui t0, 0x8010
                9 << 26 | 9 << 16,                        // addiu t1, zero, 0
                9 << 26 | 9 << 21 | 9 << 16 | 1,          // addiu t1, t1, 1
                43 << 26 | 8 << 21 | 9 << 16,             // sw t1, 0(t0)
                2 << 26 | ((loop_va >> 2) & 0x03ff_ffff), // j loop
                0,                                        // nop
            ];
            for (i, word) in words.iter().enumerate() {
                let at = ROM_START as usize + i * 4;
                rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
            }
            fn64_session::PreparedRom::from_boot_bank_for_test(
                rom,
                ROM_START,
                ROM_START + BANK_LEN,
                ENTRY,
                Default::default(),
            )
        }

        fn on_shell_session_thread<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::thread::spawn(|| {
                let out = body();
                let _ = fn64_abi::teardown_and_reset_session();
                out
            })
            .join()
            .expect("shell session thread")
        }

        fn boot_shell_guest(save_path: &Path, pak_dir: &Path, rom_sha_hex: &str) -> Rc<ControllerPakFile> {
            let prepared = synthetic_shell_kernel();
            let installed = prepared.install();
            fn64_session::configure_interactive_observation();
            fn64_abi::set_save(Box::new(
                fn64_runtime::FileSaveStorage::open_for_device(
                    save_path,
                    fn64_runtime::SaveType::Eeprom4k,
                )
                .expect("open save file"),
            ));
            let (pak_file, pak) =
                ControllerPakFile::open(pak_dir, rom_sha_hex).expect("open controller pak");
            fn64_abi::attach_controller_pak(0, pak);
            installed
                .start(fn64_session::StartOptions::default())
                .expect("start synthetic guest");
            for _ in 0..8 {
                assert!(fn64_abi::run_one_step());
            }
            Rc::new(pak_file)
        }

        fn set_pak_byte(pak_file: &ControllerPakFile, byte: u8) {
            let mut image = vec![byte; fn64_runtime::pfs::PFS_BANK_CAPACITY];
            image[0] = byte ^ 0x5a;
            pak_file.write_image(&image).expect("write pak image");
            let pak = fn64_runtime::ControllerPak::from_raw_image(image.into_boxed_slice())
                .expect("valid pak");
            fn64_abi::attach_controller_pak(0, pak);
        }

        fn write_eeprom(bytes: [u8; 8]) {
            let mut buffer = [0u32; 2];
            for (word, chunk) in buffer.iter_mut().zip(bytes.chunks_exact(4)) {
                *word = u32::from_be_bytes(chunk.try_into().unwrap());
            }
            let mut ctx = fn64_abi::RecompContext::zeroed();
            ctx.r6 = 0xffff_ffff_8000_0000;
            ctx.r7 = 8;
            // SAFETY: reads one 8-byte EEPROM block from `buffer`.
            unsafe { fn64_abi::osEepromLongWrite_recomp(buffer.as_mut_ptr().cast(), &mut ctx) };
            assert_eq!(ctx.r2, 0);
        }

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
            assert!(!states.redo_load(None));
            assert_eq!(
                board.take_notice().expect("redo notice").text,
                "Couldn't redo load: nothing to redo"
            );
            assert_eq!(board.take_notice(), None);
        }

        #[test]
        fn restart_with_existing_undo_entry_offers_before_your_last_load_banner() {
            let dir = tempfile::tempdir().expect("temp dir");
            let slots = StateSlots::new(dir.path(), [1; 32]);
            let mut ring = UndoRing::open(slots.undo_dir(), slots.rom_sha256());
            ring.push(SlotMeta::default(), b"player progress").expect("push");

            let states = SaveStates::new(slots, dir.path().join("game.sav"), Weak::new());
            let snap = states.board().snapshot();
            assert_eq!(snap.undo_depth, 1);
            assert_eq!(snap.redo_depth, 0);
            let banner = snap
                .undo_banner
                .expect("restart with an undo copy on disk must offer Undo");
            assert_eq!(banner.label, "Before your last load");
            assert!(banner.can_undo);
            assert!(!banner.can_redo);
            assert!(!banner.busy);
        }

        /// Shell-level test catching Mutant M1 (shell load skips the undo ring)
        /// and Mutant M2 (Controller Pak flush after restore is a no-op), plus
        /// verifying Undo -> Redo, damaged-newest skip notice, and restart Undo.
        #[test]
        fn shell_load_records_undo_flushes_pak_to_disk_and_supports_undo_redo_and_restart() {
            const SAVE_1: [u8; 8] = *b"slot1AAA";
            const SAVE_LIVE: [u8; 8] = *b"liveBBBB";
            on_shell_session_thread(|| {
                let dir = tempfile::tempdir().expect("temp dir");
                let rom_sha = [0x2a; 32];
                let rom_sha_hex = "2a".repeat(32);
                let save_path = dir.path().join("saves").join(format!("{rom_sha_hex}.sav"));
                std::fs::create_dir_all(save_path.parent().unwrap()).expect("saves dir");
                let pak_file = boot_shell_guest(&save_path, &dir.path().join("saves"), &rom_sha_hex);
                let slots = StateSlots::new(&dir.path().join("states"), rom_sha);
                let mut states = SaveStates::new(
                    slots.clone(),
                    save_path.clone(),
                    Rc::downgrade(&pak_file),
                );

                // Save Slot 1 with SAVE_1 and Pak byte 0x11.
                write_eeprom(SAVE_1);
                set_pak_byte(&pak_file, 0x11);
                states.save(StateSlot::One, None);
                states.finish();
                assert_eq!(std::fs::read(pak_file.path()).expect("pak 1")[0], 0x11 ^ 0x5a);

                // Advance live session and write SAVE_LIVE + Pak byte 0x22.
                for _ in 0..8 {
                    assert!(fn64_abi::run_one_step());
                }
                write_eeprom(SAVE_LIVE);
                set_pak_byte(&pak_file, 0x22);
                let live_state = capture_session().expect("capture live");
                assert_eq!(std::fs::read(pak_file.path()).expect("pak live")[0], 0x22 ^ 0x5a);

                // Load Slot 1 through SaveStates:
                // - Catches M1: undo_depth must be 1 and Undo must restore live_state.
                // - Catches M2: .p1.mpk on disk must IMMEDIATELY reflect 0x11 without any exit flush!
                assert!(states.load(StateSlot::One, None));
                let snap = states.board().snapshot();
                assert_eq!(snap.undo_depth, 1, "shell load must record safety copy in UndoRing (M1)");
                assert_eq!(snap.redo_depth, 0);
                let banner = snap.undo_banner.expect("Loaded slot 1 banner");
                assert_eq!(banner.label, "Loaded slot 1");
                assert!(banner.can_undo && !banner.can_redo);
                assert_eq!(
                    std::fs::read(pak_file.path()).expect("pak on disk after load")[0],
                    0x11 ^ 0x5a,
                    "Controller Pak file on disk must be flushed immediately after load (M2)"
                );
                assert_eq!(std::fs::read(&save_path).expect("save after load")[..8], SAVE_1);

                // Simulate restart with the safety copy on disk: new SaveStates
                // must offer "Before your last load · Undo" and actually restore live_state.
                let mut restarted = SaveStates::new(
                    slots.clone(),
                    save_path.clone(),
                    Rc::downgrade(&pak_file),
                );
                let restart_snap = restarted.board().snapshot();
                assert_eq!(restart_snap.undo_depth, 1);
                assert_eq!(
                    restart_snap.undo_banner.as_ref().map(|b| b.label.as_str()),
                    Some("Before your last load")
                );

                // Undo restores live_state, SAVE_LIVE, and flushes Pak 0x22 to disk.
                assert!(restarted.undo_load(None));
                assert_eq!(capture_session().expect("after undo"), live_state);
                assert_eq!(std::fs::read(&save_path).expect("save after undo")[..8], SAVE_LIVE);
                assert_eq!(
                    std::fs::read(pak_file.path()).expect("pak on disk after undo")[0],
                    0x22 ^ 0x5a,
                    "Controller Pak file on disk must be flushed immediately after undo (M2)"
                );
                let after_undo = restarted.board().snapshot();
                assert_eq!(after_undo.undo_depth, 0);
                assert_eq!(after_undo.redo_depth, 1);
                let undo_banner = after_undo.undo_banner.expect("redo available");
                assert!(!undo_banner.can_undo && undo_banner.can_redo);

                // Redo restores Slot 1 and flushes Pak 0x11 back to disk.
                assert!(restarted.redo_load(None));
                assert_eq!(std::fs::read(&save_path).expect("save after redo")[..8], SAVE_1);
                assert_eq!(
                    std::fs::read(pak_file.path()).expect("pak on disk after redo")[0],
                    0x11 ^ 0x5a,
                    "Controller Pak file on disk must be flushed immediately after redo (M2)"
                );
                let after_redo = restarted.board().snapshot();
                assert_eq!(after_redo.undo_depth, 1);
                assert_eq!(after_redo.redo_depth, 0);
                let redo_banner = after_redo.undo_banner.expect("undo available");
                assert!(redo_banner.can_undo && !redo_banner.can_redo);
            });
        }

        /// Shell-level test catching Mutant M3 (staged undo file left behind on
        /// disk when before_apply_backup or restore fails after stage_write).
        #[test]
        fn shell_failed_load_cleans_up_staged_undo_file() {
            on_shell_session_thread(|| {
                let dir = tempfile::tempdir().expect("temp dir");
                let rom_sha = [0x3b; 32];
                let rom_sha_hex = "3b".repeat(32);
                let save_path = dir.path().join("saves").join(format!("{rom_sha_hex}.sav"));
                std::fs::create_dir_all(save_path.parent().unwrap()).expect("saves dir");
                let pak_file = boot_shell_guest(&save_path, &dir.path().join("saves"), &rom_sha_hex);
                let slots = StateSlots::new(&dir.path().join("states"), rom_sha);
                let mut states = SaveStates::new(
                    slots.clone(),
                    save_path.clone(),
                    Rc::downgrade(&pak_file),
                );

                // Save Slot 1 while EEPROM 4K is attached.
                states.save(StateSlot::One, None);
                states.finish();

                // Switch live save device to EEPROM 16K so `state.restore()` fails
                // with `Incompatible` AFTER `stage_write` has already written
                // `undo-1.fn64state` inside `before_apply`.
                fn64_abi::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
                    fn64_runtime::SaveType::Eeprom16k,
                )));
                assert!(!states.load(StateSlot::One, None));
                assert_eq!(states.board().snapshot().undo_depth, 0);

                // Catches M3: the undo directory must have ZERO leftover staged files!
                let leftover = std::fs::read_dir(slots.undo_dir())
                    .map(|entries| entries.count())
                    .unwrap_or(0);
                assert_eq!(
                    leftover, 0,
                    "failed load must delete its uncommitted staged undo file (M3)"
                );
            });
        }

        /// Shell-level test verifying Item 3: a damaged newest undo file is
        /// skipped with a visible player notice, left intact on disk, and the
        /// older intact snapshot is restored.
        #[test]
        fn shell_undo_skips_damaged_newest_snapshot_notifies_player_and_keeps_file() {
            on_shell_session_thread(|| {
                let dir = tempfile::tempdir().expect("temp dir");
                let rom_sha = [0x4c; 32];
                let rom_sha_hex = "4c".repeat(32);
                let save_path = dir.path().join("saves").join(format!("{rom_sha_hex}.sav"));
                std::fs::create_dir_all(save_path.parent().unwrap()).expect("saves dir");
                let pak_file = boot_shell_guest(&save_path, &dir.path().join("saves"), &rom_sha_hex);
                let slots = StateSlots::new(&dir.path().join("states"), rom_sha);
                let mut states = SaveStates::new(
                    slots.clone(),
                    save_path.clone(),
                    Rc::downgrade(&pak_file),
                );

                states.save(StateSlot::One, None);
                states.finish();
                for _ in 0..6 {
                    assert!(fn64_abi::run_one_step());
                }
                let progress = capture_session().expect("progress");
                assert!(states.load(StateSlot::One, None)); // writes undo-1 (progress)
                for _ in 0..6 {
                    assert!(fn64_abi::run_one_step());
                }
                assert!(states.load(StateSlot::One, None)); // writes undo-2
                // Drain prior notices.
                while states.board().take_notice().is_some() {}

                // Corrupt payload of newest undo file (undo-2).
                let damaged_path = slots.undo_dir().join("undo-2.fn64state");
                let mut raw = std::fs::read(&damaged_path).expect("read undo-2");
                let last = raw.len() - 1;
                raw[last] ^= 0xff;
                std::fs::write(&damaged_path, &raw).expect("corrupt undo-2");

                assert!(states.undo_load(None));
                assert_eq!(capture_session().expect("restored progress"), progress);
                assert!(
                    damaged_path.exists(),
                    "damaged undo file must be left on disk, not silently deleted"
                );
                let notice = states.board().take_notice().expect("skip warning notice");
                assert!(notice.failed, "skip warning should use the prominent notice style");
                assert!(
                    notice.text.contains("Skipped 1 damaged undo snapshot"),
                    "unexpected notice: {}",
                    notice.text
                );
            });
        }

        #[test]
        fn restart_after_undo_twice_keeps_newest_ingame_save_and_offers_redo() {
            const SAVE_SLOT: [u8; 8] = *b"slotAAAA";
            const SAVE_P1: [u8; 8] = *b"prog1111";
            const SAVE_P2: [u8; 8] = *b"prog2222";
            const SAVE_BEST: [u8; 8] = *b"BESTsave";
            on_shell_session_thread(|| {
                let dir = tempfile::tempdir().expect("temp dir");
                let rom_sha = [0x51; 32];
                let rom_sha_hex = "51".repeat(32);
                let save_path = dir.path().join("saves").join(format!("{rom_sha_hex}.sav"));
                std::fs::create_dir_all(save_path.parent().unwrap()).expect("saves dir");
                let pak_file = boot_shell_guest(&save_path, &dir.path().join("saves"), &rom_sha_hex);
                let slots = StateSlots::new(&dir.path().join("states"), rom_sha);

                // Run 1: save slot 1, load twice, then play and save BESTsave in-game.
                let mut states = SaveStates::new(slots.clone(), save_path.clone(), Rc::downgrade(&pak_file));
                write_eeprom(SAVE_SLOT);
                states.save(StateSlot::One, None);
                states.finish();
                write_eeprom(SAVE_P1);
                assert!(states.load(StateSlot::One, None));
                write_eeprom(SAVE_P2);
                assert!(states.load(StateSlot::One, None));
                write_eeprom(SAVE_BEST);
                fn64_abi::flush_save().expect("flush BESTsave");
                let best_state = capture_session().expect("capture BESTsave state");
                drop(states);

                // Run 2: restart, Undo twice (now BESTsave lives only in redo), then quit.
                let mut states = SaveStates::new(slots.clone(), save_path.clone(), Rc::downgrade(&pak_file));
                assert!(states.undo_load(None));
                assert!(states.undo_load(None));
                assert_eq!(std::fs::read(&save_path).expect("sav")[..8], SAVE_P1);
                drop(states);

                // Run 3: restart must keep redo on disk, offer Redo at startup,
                // and stepping Redo twice must restore BESTsave bit-for-bit!
                let mut states = SaveStates::new(slots.clone(), save_path.clone(), Rc::downgrade(&pak_file));
                let snap = states.board().snapshot();
                assert_eq!(snap.redo_depth, 2, "restart must keep redo entries on disk");
                let banner = snap.undo_banner.expect("startup banner must offer Redo");
                assert!(banner.can_redo, "startup banner must expose Redo");
                assert!(!banner.can_undo);
                assert!(states.redo_load(None));
                assert!(states.redo_load(None));
                assert_eq!(capture_session().expect("restored BESTsave state"), best_state);
                assert_eq!(std::fs::read(&save_path).expect("sav")[..8], SAVE_BEST);
            });
        }

        #[test]
        fn undo_then_slot_save_keeps_redo_button_reachable() {
            on_shell_session_thread(|| {
                let dir = tempfile::tempdir().expect("temp dir");
                let rom_sha = [0x52; 32];
                let rom_sha_hex = "52".repeat(32);
                let save_path = dir.path().join("saves").join(format!("{rom_sha_hex}.sav"));
                std::fs::create_dir_all(save_path.parent().unwrap()).expect("saves dir");
                let pak_file = boot_shell_guest(&save_path, &dir.path().join("saves"), &rom_sha_hex);
                let slots = StateSlots::new(&dir.path().join("states"), rom_sha);
                let mut states = SaveStates::new(slots, save_path, Rc::downgrade(&pak_file));

                states.save(StateSlot::One, None);
                states.finish();
                for _ in 0..4 {
                    assert!(fn64_abi::run_one_step());
                }
                assert!(states.load(StateSlot::One, None));
                for _ in 0..16 {
                    assert!(fn64_abi::run_one_step());
                }
                let undone_state = capture_session().expect("state before undo");
                assert!(states.undo_load(None));

                // Save to Slot 2 while a redo entry exists: banner must stay visible with Redo.
                states.save(StateSlot::Two, None);
                states.finish();
                let snap = states.board().snapshot();
                assert_eq!(snap.redo_depth, 1);
                assert!(
                    snap.undo_banner.as_ref().is_some_and(|b| b.can_redo),
                    "slot save must keep Redo reachable while a redo entry exists"
                );
                assert!(states.redo_load(None));
                assert_eq!(capture_session().expect("after redo"), undone_state);
            });
        }

        #[test]
        fn damaged_or_incompatible_slot_is_marked_unloadable() {
            on_shell_session_thread(|| {
                let dir = tempfile::tempdir().expect("temp dir");
                let rom_sha = [0x61; 32];
                let rom_sha_hex = "61".repeat(32);
                let save_path = dir.path().join("saves").join(format!("{rom_sha_hex}.sav"));
                std::fs::create_dir_all(save_path.parent().unwrap()).expect("saves dir");
                let pak_file = boot_shell_guest(&save_path, &dir.path().join("saves"), &rom_sha_hex);
                let slots = StateSlots::new(&dir.path().join("states"), rom_sha);

                // Write a valid slot to Slot 1 and a damaged file to Slot 2.
                let mut states = SaveStates::new(slots.clone(), save_path.clone(), Rc::downgrade(&pak_file));
                states.save(StateSlot::One, None);
                states.finish();
                std::fs::write(slots.path(fn64_session::save_states::StateSlot::Two), b"corrupt")
                    .expect("write damaged slot 2");

                // Reopen: Slot 1 is loadable, Slot 2 is occupied but loadable == false.
                let mut reopened = SaveStates::new(slots, save_path, Rc::downgrade(&pak_file));
                let snap = reopened.board().snapshot();
                assert!(snap.slots[0].as_ref().expect("slot 1").loadable);
                assert!(!snap.slots[1].as_ref().expect("slot 2").loadable);

                // Runtime save-device incompatibility on Load also marks Slot 1 unloadable.
                fn64_abi::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
                    fn64_runtime::SaveType::Eeprom16k,
                )));
                assert!(!reopened.load(StateSlot::One, None));
                assert!(!reopened.board().snapshot().slots[0].as_ref().expect("slot 1").loadable);
            });
        }

        type InGameSave = ([u8; 8], u8);

        /// A booted synthetic guest with its save files and history directory.
        struct Rig {
            _dir: tempfile::TempDir,
            tag: u8,
            slots: StateSlots,
            save: PathBuf,
            pak: Rc<ControllerPakFile>,
        }

        impl Rig {
            fn new(tag: u8) -> Self {
                let _ = fn64_abi::teardown_and_reset_session();
                let dir = tempfile::tempdir().expect("temp dir");
                let hex = format!("{tag:02x}").repeat(32);
                let save = dir.path().join("saves").join(format!("{hex}.sav"));
                std::fs::create_dir_all(save.parent().unwrap()).expect("saves dir");
                let pak = boot_shell_guest(&save, save.parent().unwrap(), &hex);
                let slots = StateSlots::new(&dir.path().join("states"), [tag; 32]);
                Self { _dir: dir, tag, slots, save, pak }
            }

            fn open(&self) -> SaveStates {
                SaveStates::new(self.slots.clone(), self.save.clone(), Rc::downgrade(&self.pak))
            }

            /// Quit and start again: a new guest boots from the save files.
            fn restart(&mut self, states: SaveStates) -> SaveStates {
                drop(states);
                fn64_abi::flush_save().expect("flush at exit");
                let _ = fn64_abi::teardown_and_reset_session();
                let saves = self.save.parent().unwrap().to_owned();
                // Releases the open pak file's lock before the same file opens again.
                self.pak = Rc::new(
                    ControllerPakFile::open(&saves.join("parked"), &"ff".repeat(32))
                        .expect("parked pak")
                        .0,
                );
                self.pak = boot_shell_guest(&self.save, &saves, &format!("{:02x}", self.tag).repeat(32));
                self.open()
            }

            /// Save in-game to the cartridge and the Controller Pak.
            fn save_in_game(&self, (cartridge, pak): InGameSave) {
                write_eeprom(cartridge);
                fn64_abi::flush_save().expect("flush in-game save");
                set_pak_byte(&self.pak, pak);
                play(3);
            }

            fn save_on_disk(&self) -> InGameSave {
                let cartridge = std::fs::read(&self.save).expect("read .sav");
                let pak = std::fs::read(self.pak.path()).expect("read pak");
                (cartridge[..8].try_into().unwrap(), pak[1])
            }

            fn history_files(&self) -> std::collections::BTreeSet<PathBuf> {
                std::fs::read_dir(self.slots.undo_dir())
                    .map(|entries| entries.map(|entry| entry.expect("entry").path()).collect())
                    .unwrap_or_default()
            }

            fn history_file_save(&self, path: &Path) -> InGameSave {
                let raw = std::fs::read(path).expect("read history file");
                let payload =
                    fn64_session::save_states::decode_file(self.slots.rom_sha256(), &raw)
                        .expect("intact history file");
                save_in(&payload)
            }
        }

        fn play(steps: usize) {
            for _ in 0..steps {
                assert!(fn64_abi::run_one_step());
            }
        }

        fn save_in(payload: &[u8]) -> InGameSave {
            let state = LoadableState::decode(payload).expect("decode state");
            let cartridge = state.cartridge_save().expect("cartridge save")[..8]
                .try_into()
                .unwrap();
            (cartridge, state.controller_pak_image(0).expect("pak")[1])
        }

        /// Undo parks the newest in-game save on the redo stack; the next Load
        /// must not delete it there.
        fn assert_undo_then_load_keeps_newest_save(tag: u8, restart_between: bool) {
            const SLOT: InGameSave = (*b"slotAAAA", 1);
            const BEFORE: InGameSave = (*b"prog1111", 2);
            const NEWEST: InGameSave = (*b"BESTsave", 3);
            on_shell_session_thread(move || {
                let mut rig = Rig::new(tag);
                let mut states = rig.open();
                rig.save_in_game(SLOT);
                states.save(StateSlot::One, None);
                states.finish();
                rig.save_in_game(BEFORE);
                assert!(states.load(StateSlot::One, None));
                rig.save_in_game(NEWEST);
                let newest_state = capture_session().expect("newest state");
                assert!(states.undo_load(None));
                assert_eq!(rig.save_on_disk(), BEFORE);

                if restart_between {
                    states = rig.restart(states);
                }
                assert!(states.load(StateSlot::One, None));
                let held: Vec<InGameSave> =
                    rig.history_files().iter().map(|path| rig.history_file_save(path)).collect();
                assert!(held.contains(&NEWEST), "no history file holds the newest save: {held:?}");
                let snap = states.board().snapshot();
                assert_eq!((snap.undo_depth, snap.redo_depth), (2, 0));

                // The loaded state's in-game save is the active one, also after a restart.
                states = rig.restart(states);
                assert_eq!(rig.save_on_disk(), SLOT);
                assert_eq!(save_in(&capture_session().expect("live after restart")), SLOT);

                // Undo first returns to before the Load, then to the newest save.
                assert!(states.undo_load(None));
                assert_eq!(rig.save_on_disk(), BEFORE);
                assert!(states.undo_load(None));
                assert_eq!(rig.save_on_disk(), NEWEST);
                assert_eq!(capture_session().expect("restored"), newest_state);
            });
        }

        #[test]
        fn undo_then_load_keeps_the_newest_ingame_save_reachable() {
            assert_undo_then_load_keeps_newest_save(0x80, false);
        }

        #[test]
        fn undo_then_restart_then_load_keeps_the_newest_ingame_save_reachable() {
            assert_undo_then_load_keeps_newest_save(0x81, true);
        }

        /// A slot save must not hide the button that leads to a displaced save.
        #[test]
        fn slot_save_after_load_keeps_undo_button_reachable() {
            on_shell_session_thread(|| {
                let rig = Rig::new(0x82);
                let mut states = rig.open();
                rig.save_in_game((*b"slotAAAA", 1));
                states.save(StateSlot::One, None);
                states.finish();
                rig.save_in_game((*b"BESTsave", 2));
                assert!(states.load(StateSlot::One, None));
                states.save(StateSlot::Two, None);
                states.finish();
                let banner = states.board().snapshot().undo_banner.expect("banner");
                assert!(banner.can_undo && !banner.can_redo);
                assert!(states.undo_load(None));
                assert_eq!(rig.save_on_disk(), (*b"BESTsave", 2));
            });
        }

        /// The history rule restated over plain vectors.
        #[derive(Default)]
        struct HistoryModel {
            undo: Vec<Vec<u8>>,
            redo: Vec<Vec<u8>>,
        }

        impl HistoryModel {
            fn saves(&self) -> std::collections::BTreeSet<InGameSave> {
                self.undo.iter().chain(&self.redo).map(|state| save_in(state)).collect()
            }

            fn load(&mut self, live: Vec<u8>) {
                while let Some(state) = self.redo.pop() {
                    self.undo.push(state);
                }
                self.undo.push(live);
                Self::trim(&mut self.undo, &self.redo);
            }

            fn trim(stack: &mut Vec<Vec<u8>>, other: &[Vec<u8>]) {
                let mut index = 0;
                while stack.len() - index > 8 {
                    let save = save_in(&stack[index]);
                    let copies = stack.iter().chain(other).filter(|state| save_in(state) == save);
                    if copies.count() > 1 {
                        stack.remove(index);
                    } else {
                        index += 1;
                    }
                }
            }
        }

        /// 12 seeds of 60 steps mixing play, in-game saves, Load, Undo, Redo,
        /// slot saves and real restarts. Only an in-game save may replace an
        /// in-game save: every other step keeps each one live or in history.
        fn assert_random_history_never_loses_an_ingame_save(seeds: std::ops::RangeInclusive<u64>) {
            use std::collections::{BTreeMap, BTreeSet};
            on_shell_session_thread(move || {
                let mut deepest = 0;
                let mut loads_with_redo = 0;
                for seed in seeds {
                    let mut rig = Rig::new(0x60 + seed as u8);
                    let mut states = rig.open();
                    let mut model = HistoryModel::default();
                    let mut slots: [Option<Vec<u8>>; 4] = Default::default();
                    let mut file_saves: BTreeMap<PathBuf, InGameSave> = BTreeMap::new();
                    let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                    let mut newest = (*b"FIRSTsav", 0);
                    let mut written = 0u32;
                    rig.save_in_game(newest);
                    let mut kept = BTreeSet::from([newest]);
                    for step in 0..60 {
                        rng ^= rng << 13;
                        rng ^= rng >> 7;
                        rng ^= rng << 17;
                        let slot = ((rng >> 40) % 4) as usize;
                        let op = match (rng >> 20) % 10 {
                            0 | 1 => "in-game save",
                            2 | 3 => "load",
                            4 | 5 => "undo",
                            6 => "redo",
                            7 => "slot save",
                            _ => "restart",
                        };
                        let at = format!("seed {seed} step {step} {op}");
                        match op {
                            "in-game save" => {
                                written += 1;
                                newest = (
                                    format!("S{seed:02}N{written:04}").as_bytes().try_into().unwrap(),
                                    (written % 3) as u8,
                                );
                                rig.save_in_game(newest);
                            }
                            "load" => {
                                let live = capture_session().expect("live");
                                let loaded = states.load(StateSlot::ALL[slot], None);
                                assert_eq!(loaded, slots[slot].is_some(), "{at}");
                                if let Some(target) = &slots[slot] {
                                    loads_with_redo += usize::from(!model.redo.is_empty());
                                    model.load(live);
                                    assert_eq!(&capture_session().expect("loaded"), target, "{at}");
                                }
                            }
                            "undo" | "redo" => {
                                let live = capture_session().expect("live");
                                let undo = op == "undo";
                                let done = if undo { states.undo_load(None) } else { states.redo_load(None) };
                                let (from, to) = if undo {
                                    (&mut model.undo, &mut model.redo)
                                } else {
                                    (&mut model.redo, &mut model.undo)
                                };
                                assert_eq!(done, !from.is_empty(), "{at}");
                                if let Some(target) = from.pop() {
                                    to.push(live);
                                    HistoryModel::trim(to, from);
                                    assert_eq!(capture_session().expect("restored"), target, "{at}");
                                }
                            }
                            "slot save" => {
                                states.save(StateSlot::ALL[slot], None);
                                states.finish();
                                slots[slot] = Some(capture_session().expect("slot state"));
                            }
                            _ => states = rig.restart(states),
                        }

                        let snap = states.board().snapshot();
                        let depths = (snap.undo_depth, snap.redo_depth);
                        assert_eq!(depths, (model.undo.len(), model.redo.len()), "{at}");
                        deepest = deepest.max(depths.0);
                        let banner = snap.undo_banner.as_ref();
                        assert_eq!(banner.is_some_and(|b| b.can_undo), depths.0 > 0, "{at}");
                        assert_eq!(banner.is_some_and(|b| b.can_redo), depths.1 > 0, "{at}");

                        let files = rig.history_files();
                        assert_eq!(files.len(), depths.0 + depths.1, "{at}: {files:?}");
                        file_saves.retain(|path, _| files.contains(path));
                        for path in files {
                            let save = rig.history_file_save(&path);
                            file_saves.insert(path, save);
                        }
                        let mut now: BTreeSet<InGameSave> = file_saves.values().copied().collect();
                        assert_eq!(now, model.saves(), "{at}");
                        now.insert(rig.save_on_disk());
                        assert!(now.contains(&newest), "{at} lost the newest in-game save");
                        if op != "in-game save" {
                            assert!(kept.is_subset(&now), "{at} lost {:?}", kept.difference(&now));
                        }
                        kept = now;
                    }

                    // Every kept save is reachable with the buttons after one more restart.
                    states = rig.restart(states);
                    let mut reached = BTreeSet::from([rig.save_on_disk()]);
                    while states.redo_load(None) {
                        reached.insert(rig.save_on_disk());
                    }
                    while states.undo_load(None) {
                        reached.insert(rig.save_on_disk());
                    }
                    assert!(kept.is_subset(&reached), "seed {seed}: {:?}", kept.difference(&reached));
                }
                assert!(loads_with_redo > 0, "no Load ran with undone states");
                println!("deepest undo {deepest}, loads with undone states {loads_with_redo}");
            });
        }

        #[test]
        fn random_history_seeds_1_to_4_never_lose_an_ingame_save() {
            assert_random_history_never_loses_an_ingame_save(1..=4);
        }

        #[test]
        fn random_history_seeds_5_to_8_never_lose_an_ingame_save() {
            assert_random_history_never_loses_an_ingame_save(5..=8);
        }

        #[test]
        fn random_history_seeds_9_to_12_never_lose_an_ingame_save() {
            assert_random_history_never_loses_an_ingame_save(9..=12);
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

    #[test]
    fn pending_transition_guard_ignores_duplicate_load_undo_and_redo() {
        let board = SaveStateBoard::default();
        assert!(board.try_begin_transition(Some(StateSlot::One)));
        assert!(
            !board.try_begin_transition(Some(StateSlot::One)),
            "double-click on same slot must be ignored while pending"
        );
        assert!(
            !board.try_begin_transition(Some(StateSlot::Two)),
            "second Load must be ignored while pending"
        );
        assert!(
            !board.try_begin_transition(None),
            "Undo/Redo must be ignored while a Load is pending"
        );
        board.finish_transition();
        assert!(board.try_begin_transition(None));
        assert!(!board.try_begin_transition(Some(StateSlot::One)));
        board.finish_transition();
    }
}
