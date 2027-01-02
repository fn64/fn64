//! Save-state slots and Undo / Redo Load history of the running game.
//!
//! The emulation thread owns the session, so it captures, restores, and runs
//! safety captures inside `restore_session`'s `before_apply` hook; the window
//! thread owns the keys, the drawer, live preview thumbnails, pending-action
//! gating, and the toast. [`SaveStateBoard`] carries slot metadata, undo/redo
//! banner state, and notices back to the window.

use crate::save_preview::Thumbnail;
use fn64_ui::couch::StateSlot;
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// Dedicated offline auto-save filename stored beside `slot-{1..4}.fn64save`
/// so periodic and exit auto-saves never overwrite manual slots.
#[allow(dead_code)]
pub const AUTO_SAVE_FILE_NAME: &str = "auto.fn64save";

/// Default periodic auto-save interval (5 minutes).
#[allow(dead_code)]
pub const AUTO_SAVE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Offline periodic + clean-exit auto-save policy scheduler.
///
/// Never schedules auto-saves when disabled or during online matches
/// (`in_match == true`).
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct AutoSaveScheduler {
    enabled: bool,
    interval: Duration,
    last_saved_at: Option<Instant>,
}

impl Default for AutoSaveScheduler {
    fn default() -> Self {
        Self::new(true)
    }
}

#[allow(dead_code)]
impl AutoSaveScheduler {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            interval: AUTO_SAVE_INTERVAL,
            last_saved_at: None,
        }
    }

    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval.max(Duration::from_secs(1));
        self
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.last_saved_at = None;
        }
    }

    pub const fn interval(&self) -> Duration {
        self.interval
    }

    pub fn record_saved(&mut self, now: Instant) {
        self.last_saved_at = Some(now);
    }

    /// Returns `true` when an offline periodic auto-save is due at `now`.
    /// The first tick anchors the timer without firing immediately on frame 0.
    pub fn should_auto_save_tick(&mut self, now: Instant, in_match: bool) -> bool {
        if !self.enabled || in_match {
            return false;
        }
        let Some(last) = self.last_saved_at else {
            self.last_saved_at = Some(now);
            return false;
        };
        if now.saturating_duration_since(last) >= self.interval {
            self.last_saved_at = Some(now);
            true
        } else {
            false
        }
    }

    /// Returns `true` when a clean-exit auto-save should be written.
    pub const fn should_auto_save_on_exit(&self, in_match: bool) -> bool {
        self.enabled && !in_match
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardAvailability {
    #[cfg_attr(
        all(fn64_game_linked, not(test)),
        expect(dead_code, reason = "only runtime sessions populate the shared board")
    )]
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
    pub unloadable_reason: Option<fn64_ui::couch::UnloadableReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingSlotOp {
    #[cfg(fn64_runtime_rom)]
    Saving,
    Loading,
}

impl PendingSlotOp {
    pub const fn status_label(self) -> &'static str {
        match self {
            #[cfg(fn64_runtime_rom)]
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

/// Why some of the player's saves may be lost. Its text stays over the game for
/// as long as that is so, unlike a [`Notice`]. The worst comes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Warning {
    #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
    RecordingStopped,
    /// The pak file refuses the game's changes.
    PakNotSaving,
    /// As above, and the player asked to quit and reads where a copy is.
    PakRescued,
    /// The cartridge save has no file, or the file refuses it.
    CartridgeNotSaving,
    /// The game runs without the pak it should have.
    PakUnused,
    /// A load, undo or redo put a save in the game that its file does not hold.
    #[cfg(fn64_runtime_rom)]
    LoadNotStored,
}

#[derive(Clone, Debug, Default)]
pub struct BoardSnapshot {
    pub availability: BoardAvailability,
    pub slots: [Option<BoardSlot>; 4],
    pub pending_slot: Option<(StateSlot, PendingSlotOp)>,
    pub undo_banner: Option<BoardUndoBanner>,
    pub undo_depth: usize,
    pub redo_depth: usize,
    /// Why some history files on disk have no button.
    pub history_note: Option<String>,
    pub live_play_time_secs: Option<u64>,
    pub warnings: BTreeMap<Warning, Cow<'static, str>>,
}

#[derive(Debug)]
struct BoardState {
    snapshot: BoardSnapshot,
    auto_save: Option<BoardSlot>,
    auto_save_unavailable: Option<String>,
    auto_save_enabled: bool,
    pending_transition: bool,
    notices: VecDeque<Notice>,
}

impl Default for BoardState {
    fn default() -> Self {
        Self {
            snapshot: BoardSnapshot::default(),
            auto_save: None,
            auto_save_unavailable: None,
            auto_save_enabled: true,
            pending_transition: false,
            notices: VecDeque::new(),
        }
    }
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

    /// Latest pinned Auto-Save card metadata (strictly separate from Slots 1–4).
    #[allow(dead_code)]
    pub fn auto_save(&self) -> Option<BoardSlot> {
        self.lock().auto_save.clone()
    }

    #[allow(dead_code)]
    pub fn set_auto_save(&self, slot: Option<BoardSlot>) {
        self.lock().auto_save = slot;
    }

    /// Honest unavailability reason when Auto-Save is refused (for example in
    /// confined mod-profile directories or when no backing directory exists).
    #[allow(dead_code)]
    pub fn auto_save_unavailable_reason(&self) -> Option<String> {
        self.lock().auto_save_unavailable.clone()
    }

    #[allow(dead_code)]
    pub fn set_auto_save_unavailable(&self, reason: Option<String>) {
        let mut board = self.lock();
        if reason.is_some() {
            board.auto_save = None;
        }
        board.auto_save_unavailable = reason;
    }

    #[allow(dead_code)]
    pub fn auto_save_enabled(&self) -> bool {
        self.lock().auto_save_enabled
    }

    #[allow(dead_code)]
    pub fn set_auto_save_enabled(&self, enabled: bool) {
        self.lock().auto_save_enabled = enabled;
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
        board.snapshot.history_note = None;
    }

    #[cfg(fn64_runtime_rom)]
    pub fn set_pending_slot(&self, pending: Option<(StateSlot, PendingSlotOp)>) {
        self.lock().snapshot.pending_slot = pending;
    }

    #[cfg(fn64_runtime_rom)]
    pub fn set_undo_busy(&self, busy: bool) {
        if let Some(banner) = &mut self.lock().snapshot.undo_banner {
            banner.busy = busy;
        }
    }

    /// Say why `action` cannot run in a session without save states.
    pub fn refuse(&self, action: &str) {
        self.finish_transition();
        let reason = match &self.lock().snapshot.availability {
            BoardAvailability::Unavailable(reason) => reason.clone(),
            BoardAvailability::Available => "This session has no save states.".to_owned(),
        };
        self.post(format!("Couldn't {action}. {reason}"), true);
    }

    pub fn take_notice(&self) -> Option<Notice> {
        self.lock().notices.pop_front()
    }

    pub fn post(&self, text: String, failed: bool) {
        println!("[fn64-shell] {text}");
        let notice = Notice { text, failed };
        let mut board = self.lock();
        // Waiting notices take turns, so a key pressed ten times must not fill
        // the next twenty seconds.
        if board.notices.back() != Some(&notice) {
            board.notices.push_back(notice);
        }
    }

    pub fn warn(&self, cause: Warning, text: impl Into<Cow<'static, str>>) {
        self.lock().snapshot.warnings.insert(cause, text.into());
    }

    /// Tell a player who wants to leave what that would lose. Returns whether
    /// they had `read` just this when they asked.
    pub fn warn_leaving(
        &self,
        cause: Warning,
        text: impl Into<Cow<'static, str>>,
        read: &crate::leave::Read,
    ) -> bool {
        let text = text.into();
        let known = read.has(cause, &text);
        self.warn(cause, text);
        known
    }

    /// `true` if the player was being warned about `cause`.
    pub fn clear_warning(&self, cause: Warning) -> bool {
        self.lock().snapshot.warnings.remove(&cause).is_some()
    }

    #[cfg(any(test, fn64_runtime_rom))]
    pub fn has_warning(&self, cause: Warning) -> bool {
        self.lock().snapshot.warnings.contains_key(&cause)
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
    fn set_slot_unloadable(
        &self,
        slot: StateSlot,
        reason: fn64_ui::couch::UnloadableReason,
    ) {
        if let Some(info) = &mut self.lock().snapshot.slots[slot.index()] {
            info.loadable = false;
            info.unloadable_reason = Some(reason);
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
    fn set_history_note(&self, note: Option<String>) {
        self.lock().snapshot.history_note = note;
    }

    /// After a failed Undo or Redo: keep the banner's text, offer only what the
    /// history still holds.
    #[cfg(fn64_runtime_rom)]
    fn set_history_depths(&self, undo_depth: usize, redo_depth: usize) {
        let mut board = self.lock();
        board.snapshot.undo_depth = undo_depth;
        board.snapshot.redo_depth = redo_depth;
        if undo_depth + redo_depth == 0 {
            board.snapshot.undo_banner = None;
        }
        if let Some(banner) = &mut board.snapshot.undo_banner {
            banner.can_undo = undo_depth > 0;
            banner.can_redo = redo_depth > 0;
        }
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

#[cfg(fn64_runtime_rom)]
pub(crate) const OLDER_FN64_STATE_NOTE: &str =
    fn64_ui::couch::UnloadableReason::OlderVersion.player_note();

#[cfg(fn64_runtime_rom)]
pub(crate) fn player_blocker_reason(raw: &str) -> String {
    if raw.contains("catalog lane") {
        "Save states are not available for this build mode. Your in-game save is safe.".to_owned()
    } else {
        format!("Save states are not available: {raw}.")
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
pub use session::{locked_out, Restore, SaveStates};
#[cfg(fn64_runtime_rom)]
pub(crate) mod archive;
#[cfg(fn64_runtime_rom)]
#[allow(unused_imports)]
pub use session::AutoSaveSlot;

#[cfg(fn64_runtime_rom)]
mod session {
    use super::archive::Desktop;
    use super::*;
    use crate::save_file::ControllerPakFile;
    use fn64_boot_harness::pinned_dir::{Access, PinnedDir, Staged};
    #[cfg(test)]
    use fn64_session::save_states::capture_session;
    use fn64_session::save_states::{read_bounded, CaptureWait, StateArchive};
    use fn64_session::save_states::{
        capture_session_with_extension, check_save_state_policy,
        prepare_extension_restore_from_meta,
        validate_extension_checkpoint_policy, validate_slot_meta_policy, write_atomically,
        InGameSaves, LoadableState, ModProfileStatePolicy, SaveBlocker, SaveFiles, SaveStateError,
        SaveStatePolicy, SlotMeta, SlotSummary, StateFileError, StateSlots, StatesLock,
        StatesLockError, UndoOutcome, UndoRing, MASTER_CLOCK_HZ,
    };
    use std::error::Error;
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::rc::{Rc, Weak};
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    /// Bounded wait for draining an in-flight background auto-save write on
    /// clean exit or before a load so shutdown never hangs indefinitely.
    const AUTO_SAVE_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
    const CONFINED_AUTO_SAVE_UNAVAILABLE: &str =
        "Auto-save is unavailable in confined or unbacked save-state directories.";

    /// Dedicated atomic storage for `<states>/<rom-digest>/auto.fn64save`,
    /// completely isolated from manual `slot-{1..4}.fn64save`.
    #[derive(Clone, Debug)]
    pub struct AutoSaveSlot {
        rom_dir: PathBuf,
        rom_sha256: [u8; 32],
        policy: SaveStatePolicy,
    }

    impl AutoSaveSlot {
        /// Construct an unconfined auto-save slot if `rom_dir` is a non-empty
        /// directory path (never falls back to `"."`).
        pub fn try_new(
            rom_dir: PathBuf,
            rom_sha256: [u8; 32],
            policy: SaveStatePolicy,
        ) -> Option<Self> {
            if rom_dir.as_os_str().is_empty() || rom_dir == Path::new(".") {
                return None;
            }
            Some(Self {
                rom_dir,
                rom_sha256,
                policy,
            })
        }

        /// Derive an unconfined auto-save slot from `slots`. Returns `None`
        /// (refusing plain path I/O) when `confined == true` or when no valid
        /// parent directory exists.
        pub fn from_slots(slots: &StateSlots, confined: bool) -> Option<Self> {
            if confined {
                return None;
            }
            let rom_dir = slots.undo_dir().parent()?.to_path_buf();
            Self::try_new(rom_dir, slots.rom_sha256(), slots.policy().clone())
        }

        pub fn set_policy(&mut self, policy: SaveStatePolicy) {
            self.policy = policy;
        }

        pub fn path(&self) -> PathBuf {
            self.rom_dir.join(AUTO_SAVE_FILE_NAME)
        }

        /// Encode metadata (including 160x120 thumbnail) + compressed payload
        /// and publish atomically to `auto.fn64save`.
        pub fn write_with_meta(&self, meta: &SlotMeta, payload: &[u8]) -> Result<(), StateFileError> {
            match std::fs::File::open(self.path()) {
                Ok(file) => {
                    Desktop.metadata(self.rom_sha256, &read_bounded(file)?)?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let encoded = Desktop.encode(self.rom_sha256, meta, payload)?;
            write_atomically(&self.path(), &encoded)?;
            Ok(())
        }

        /// Read and verify `auto.fn64save`, returning its metadata (with
        /// embedded thumbnail) and decompressed session payload.
        pub fn read_with_meta(&self) -> Result<(SlotMeta, Vec<u8>), StateFileError> {
            let path = self.path();
            let file = std::fs::File::open(&path).map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => StateFileError::Empty,
                _ => StateFileError::Io(error),
            })?;
            Desktop.decode(self.rom_sha256, &read_bounded(file)?)
        }

        /// Verify the archive before offering the card for console restore.
        pub fn summary(&self) -> Option<BoardSlot> {
            let path = self.path();
            if !path.is_file() {
                return None;
            }
            let live_rules = fn64_abi::memory_rules::active_simulation_rules_digest();
            match std::fs::File::open(&path)
                .map_err(StateFileError::from)
                .and_then(read_bounded)
                .and_then(|bytes| Desktop.metadata(self.rom_sha256, &bytes))
            {
                Ok(meta) => {
                    let unloadable_reason =
                        validate_slot_meta_policy(&meta, live_rules, &self.policy)
                            .and_then(|()| {
                                validate_extension_checkpoint_policy(
                                    meta.extension_checkpoint.as_ref(),
                                    self.policy.extension_digest,
                                    true,
                                )
                            })
                            .err()
                            .map(|err| classify_state_file_error(&err));
                    Some(BoardSlot {
                        saved_at: meta.saved_at().unwrap_or(SystemTime::UNIX_EPOCH),
                        play_time_secs: meta.play_time_secs,
                        thumbnail: meta.thumbnail.as_ref().map(Thumbnail::from_slot_thumbnail),
                        loadable: unloadable_reason.is_none(),
                        unloadable_reason,
                    })
                }
                Err(err) => {
                    let saved_at = std::fs::metadata(&path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    Some(BoardSlot {
                        saved_at,
                        play_time_secs: None,
                        thumbnail: None,
                        loadable: false,
                        unloadable_reason: Some(classify_state_file_error(&err)),
                    })
                }
            }
        }
    }

    /// Suffix of the save files a load is about to replace.
    const BACKUP_SUFFIX: &str = ".pre-load.bak";

    #[derive(Clone, Copy)]
    pub enum Restore {
        Slot(StateSlot),
        Undo,
        Redo,
    }

    /// Fields between two looks at whether a loaded save reached its files.
    const STORED_CHECK_FIELDS: u32 = 60;

    #[derive(Clone, Copy)]
    enum Request {
        Save(StateSlot),
        Load(Restore),
        AutoSave,
        AutoLoad,
    }

    struct PendingCapture {
        wait: CaptureWait,
        request: Request,
        thumbnail: Option<Thumbnail>,
    }

    struct PendingAutoWrite {
        board_slot: BoardSlot,
        result_rx: mpsc::Receiver<Result<(), StateFileError>>,
        handle: JoinHandle<()>,
    }

    /// The emulation thread's half: it must own the running session.
    pub struct SaveStates {
        slots: StateSlots,
        auto_save: Option<AutoSaveSlot>,
        undo: UndoRing,
        cartridge_save: PathBuf,
        controller_pak: Weak<ControllerPakFile>,
        board: SaveStateBoard,
        /// Compression and the disk write of the last manual slot save.
        writer: Option<(StateSlot, BoardSlot, JoinHandle<Result<(), StateFileError>>)>,
        /// Background compression and atomic disk write of the last auto-save.
        auto_writer: Option<PendingAutoWrite>,
        pending_capture: Option<PendingCapture>,
        fields_since_stored_check: u32,
        /// `None` only in tests, which open one folder several times.
        _lock: Option<StatesLock>,
    }

    impl Drop for SaveStates {
        fn drop(&mut self) {
            self.interrupt_capture();
            self.finish();
        }
    }

    /// What the player reads when this copy may not write save states.
    pub fn locked_out(error: &StatesLockError) -> String {
        const OFF: &str = "Load, Undo, Redo and slot saves are disabled";
        match error {
            StatesLockError::InUse => format!(
                "Another fn64 window is already running this game — {OFF} here to protect your \
                 progress. Close the other window and start this game again to use them."
            ),
            StatesLockError::Io(error) => {
                format!("fn64 couldn't lock this game's save-state folder, so {OFF}: {error}.")
            }
        }
    }

    impl SaveStates {
        /// `cartridge_save` and `controller_pak` are the player's save files,
        /// backed up before a load replaces what they hold. The per-game lock
        /// carries the ROM digest and is held as long as the result.
        #[allow(dead_code)]
        pub fn open(
            lock: StatesLock,
            cartridge_save: PathBuf,
            controller_pak: Weak<ControllerPakFile>,
        ) -> Self {
            Self::open_with_policy(
                lock,
                cartridge_save,
                controller_pak,
                SaveStatePolicy::default(),
            )
        }

        /// Open save states with an explicit [`SaveStatePolicy`] (carrying mod
        /// profile receipt `R`/`S` and active `WriteOnce` sequences when active).
        pub fn open_with_policy(
            lock: StatesLock,
            cartridge_save: PathBuf,
            controller_pak: Weak<ControllerPakFile>,
            policy: SaveStatePolicy,
        ) -> Self {
            let slots = lock.slots().with_policy(policy).with_archive(&Desktop);
            Self::new_inner(slots, cartridge_save, controller_pak, false, Some(lock))
        }

        /// Open confined mod-profile save states strictly through pinned
        /// directory handles for `states/<D>` and `states/<D>/undo`.
        pub fn open_confined_with_policy(
            lock: StatesLock,
            cartridge_save: PathBuf,
            controller_pak: Weak<ControllerPakFile>,
            policy: SaveStatePolicy,
        ) -> Result<Self, StatesLockError> {
            let slots = lock
                .slots_confined()?
                .with_policy(policy)
                .with_archive(&Desktop);
            Ok(Self::new_inner(
                slots,
                cartridge_save,
                controller_pak,
                true,
                Some(lock),
            ))
        }

        #[cfg(test)]
        fn new(
            slots: StateSlots,
            cartridge_save: PathBuf,
            controller_pak: Weak<ControllerPakFile>,
        ) -> Self {
            Self::new_inner(slots, cartridge_save, controller_pak, false, None)
        }

        fn new_inner(
            slots: StateSlots,
            cartridge_save: PathBuf,
            controller_pak: Weak<ControllerPakFile>,
            confined: bool,
            lock: Option<StatesLock>,
        ) -> Self {
            let auto_save = AutoSaveSlot::from_slots(&slots, confined);
            let undo = slots.open_undo_ring();
            let board = SaveStateBoard::default();
            let initial_slots = summaries_to_board_slots(&slots, slots.slot_summaries());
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
            if let Some(auto) = &auto_save {
                board.set_auto_save_unavailable(None);
                board.set_auto_save(auto.summary());
            } else {
                board.set_auto_save_unavailable(Some(CONFINED_AUTO_SAVE_UNAVAILABLE.to_owned()));
            }
            board.set_history_note(other_versions_note(undo.other_versions()));
            Self {
                slots,
                auto_save,
                undo,
                cartridge_save,
                controller_pak,
                board,
                writer: None,
                auto_writer: None,
                pending_capture: None,
                fields_since_stored_check: 0,
                _lock: lock,
            }
        }

        pub fn start_quick_launch(
            &self,
            paths: &crate::profile_paths::ProfilePaths,
            mask: u8,
        ) -> crate::quick_launch::LiveLaunch {
            crate::quick_launch::LiveLaunch::start(
                paths,
                self.slots.rom_sha256(),
                mask,
                self.slots.policy(),
            )
        }

        pub fn board(&self) -> SaveStateBoard {
            self.board.clone()
        }

        /// Update the explicit live [`SaveStatePolicy`] (e.g. after installing
        /// memory rules) and re-scan slots and undo/redo history.
        #[allow(dead_code)]
        pub fn set_policy(&mut self, policy: SaveStatePolicy) {
            self.slots.set_policy(policy.clone());
            if let Some(auto) = &mut self.auto_save {
                auto.set_policy(policy.clone());
            }
            self.undo.set_policy(policy);
            self.refresh_slots();
        }

        /// Re-scan slot headers and undo/redo history against the currently
        /// installed simulation policy (such as active M1 memory rules
        /// installed after `open`), updating the UI board with surviving undo
        /// and redo entries.
        pub fn refresh_slots(&mut self) {
            self.undo.reload_from_disk();
            let slots = summaries_to_board_slots(&self.slots, self.slots.slot_summaries());
            let banner = (!self.undo.is_empty() || self.undo.has_redo()).then(|| {
                let label = if !self.undo.is_empty() {
                    "Before your last load"
                } else {
                    "Back to pre-load state"
                };
                BoardUndoBanner {
                    label: label.to_owned(),
                    can_undo: !self.undo.is_empty(),
                    can_redo: self.undo.has_redo(),
                    busy: false,
                }
            });
            self.board
                .set_available_slots(slots, banner, self.undo.len(), self.undo.redo_len());
            if let Some(auto) = &self.auto_save {
                self.board.set_auto_save_unavailable(None);
                self.board.set_auto_save(auto.summary());
            } else {
                self.board
                    .set_auto_save_unavailable(Some(CONFINED_AUTO_SAVE_UNAVAILABLE.to_owned()));
            }
            self.board
                .set_history_note(other_versions_note(self.undo.other_versions()));
        }

        /// Path of the dedicated offline Auto-Save file (`auto.fn64save`), or
        /// `None` when auto-save is disabled (confined or unbacked directory).
        #[allow(dead_code)]
        pub fn auto_save_path(&self) -> Option<PathBuf> {
            self.auto_save.as_ref().map(AutoSaveSlot::path)
        }

        /// Capture the live session on the session thread and offload zlib
        /// compression + atomic `.tmp` + fsync + rename of `auto.fn64save` to
        /// a background worker thread so periodic auto-save never stalls frame
        /// pacing. Leaves manual Slots 1–4 untouched and refuses during online
        /// matches or confined/unbacked directories.
        #[allow(dead_code)]
        pub fn save_auto(&mut self, thumbnail: Option<Thumbnail>, in_match: bool) -> bool {
            if in_match {
                self.board
                    .post("Auto-save is disabled during online matches.".to_owned(), true);
                return false;
            }
            let Some(auto_slot) = self.auto_save.clone() else {
                self.board
                    .post(CONFINED_AUTO_SAVE_UNAVAILABLE.to_owned(), true);
                return false;
            };
            self.finish();
            if self.defer(Request::AutoSave, &thumbnail) {
                return true;
            }
            let (payload, extension_checkpoint) = match self.capture() {
                Ok(captured) => captured,
                Err(error) => {
                    if let SaveStateError::Unsupported(reason) = error {
                        self.board.set_unavailable(player_blocker_reason(reason));
                    }
                    let msg = player_slot_error(&error);
                    self.board
                        .post(format!("Couldn't auto-save: {msg}"), true);
                    return false;
                }
            };
            let saved_at = SystemTime::now();
            let play_time_secs = Some(fn64_abi::sim_time() / MASTER_CLOCK_HZ);
            let meta = SlotMeta::from_system_time(
                saved_at,
                play_time_secs,
                thumbnail.as_ref().map(Thumbnail::to_slot_thumbnail),
            )
            .with_live_memory_rules()
            .with_mod_profile(self.slots.policy().mod_profile)
            .with_extension_checkpoint(extension_checkpoint);
            let board_slot = BoardSlot {
                saved_at,
                play_time_secs,
                thumbnail,
                loadable: true,
                unloadable_reason: None,
            };
            let (tx, rx) = mpsc::sync_channel(1);
            match std::thread::Builder::new()
                .name("fn64-auto-save".into())
                .spawn(move || {
                    let res = auto_slot.write_with_meta(&meta, &payload);
                    let _ = tx.send(res);
                }) {
                Ok(handle) => {
                    self.auto_writer = Some(PendingAutoWrite {
                        board_slot,
                        result_rx: rx,
                        handle,
                    });
                    true
                }
                Err(error) => {
                    self.board
                        .post(format!("Couldn't start auto-save writer: {error}"), true);
                    false
                }
            }
        }

        /// Poll a completed background auto-save without blocking the session
        /// thread. Returns `true` if a finished write was retired.
        fn poll_auto(&mut self) -> bool {
            let ready = self
                .auto_writer
                .as_ref()
                .is_some_and(|pending| pending.handle.is_finished());
            if !ready {
                return false;
            }
            let Some(pending) = self.auto_writer.take() else {
                return false;
            };
            let outcome = pending.result_rx.try_recv().ok();
            let _ = pending.handle.join();
            self.apply_auto_write_outcome(pending.board_slot, outcome);
            true
        }

        /// Wait up to `timeout` for an in-flight background auto-save to finish
        /// (used on clean exit and before restores). Returns `true` when no
        /// background auto-save remains pending.
        #[allow(dead_code)]
        pub fn finish_auto_within(&mut self, timeout: Duration) -> bool {
            let Some(pending) = self.auto_writer.take() else {
                return true;
            };
            match pending.result_rx.recv_timeout(timeout) {
                Ok(result) => {
                    let _ = pending.handle.join();
                    self.apply_auto_write_outcome(pending.board_slot, Some(result));
                    true
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = pending.handle.join();
                    self.apply_auto_write_outcome(pending.board_slot, None);
                    true
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Detach cleanly after bounded timeout so clean exit never hangs.
                    self.board.post(
                        "Auto-save flush timed out while shutting down.".to_owned(),
                        true,
                    );
                    false
                }
            }
        }

        fn apply_auto_write_outcome(
            &self,
            board_slot: BoardSlot,
            outcome: Option<Result<(), StateFileError>>,
        ) {
            match outcome {
                Some(Ok(())) => {
                    self.board.set_auto_save(Some(board_slot));
                    self.board.post("Auto-saved".to_owned(), false);
                }
                Some(Err(error)) => {
                    self.board
                        .post(format!("Couldn't auto-save: {error}"), true);
                }
                None => {
                    self.board
                        .post("Couldn't auto-save: the writer stopped".to_owned(), true);
                }
            }
        }

        /// Restore the dedicated offline Auto-Save slot through the full
        /// UndoRing + save-file backup/persist safety pipeline. Refuses during
        /// online matches or confined/unbacked directories.
        #[allow(dead_code)]
        pub fn load_auto(&mut self, safety_thumbnail: Option<Thumbnail>, in_match: bool) -> bool {
            if in_match {
                self.board.finish_transition();
                self.board.post(
                    "Auto-save cannot be loaded during online matches.".to_owned(),
                    true,
                );
                return false;
            }
            if self.auto_save.is_none() {
                self.board.finish_transition();
                self.board
                    .post(CONFINED_AUTO_SAVE_UNAVAILABLE.to_owned(), true);
                return false;
            }
            self.finish();
            if self
                .auto_save
                .as_ref()
                .is_some_and(|slot| slot.summary().is_some_and(|info| info.loadable))
                && self.defer(Request::AutoLoad, &safety_thumbnail)
            {
                return false;
            }
            let loaded = self.try_load_auto(safety_thumbnail);
            self.board.finish_transition();
            match &loaded {
                Ok(not_persisted) => {
                    self.board.set_history_state(
                        Some(BoardUndoBanner {
                            label: "Loaded Auto-Save".to_owned(),
                            can_undo: !self.undo.is_empty(),
                            can_redo: self.undo.has_redo(),
                            busy: false,
                        }),
                        self.undo.len(),
                        self.undo.redo_len(),
                    );
                    self.refresh_play_time();
                    if self.note_stored("Loaded Auto-Save", not_persisted.as_deref()) {
                        self.board.post("Loaded Auto-Save".to_owned(), false);
                    }
                }
                Err(error) => {
                    if let Some(reason) = classify_slot_error(error.as_ref()) {
                        if let Some(mut info) = self.board.auto_save() {
                            info.loadable = false;
                            info.unloadable_reason = Some(reason);
                            self.board.set_auto_save(Some(info));
                        }
                    }
                    let msg = player_slot_error(error.as_ref());
                    self.board
                        .post(format!("Couldn't load Auto-Save: {msg}"), true);
                }
            }
            loaded.is_ok()
        }

        fn try_load_auto(
            &mut self,
            safety_thumbnail: Option<Thumbnail>,
        ) -> Result<Option<String>, Box<dyn Error>> {
            let auto_slot = self
                .auto_save
                .as_ref()
                .ok_or_else(|| io::Error::other(CONFINED_AUTO_SAVE_UNAVAILABLE))?;
            let (meta, raw) = auto_slot.read_with_meta()?;
            check_save_state_policy(&meta, self.slots.policy())?;
            let prepared_extension =
                prepare_extension_restore_from_meta(&meta, self.slots.policy())?;
            let state = LoadableState::decode(&raw)?;
            let loaded_saves = InGameSaves::of(&state);
            let mut files = self.player_save_files();
            state.check()?;
            files.check(&state)?;
            let mod_profile = self.slots.policy().mod_profile;
            self.undo.load_with_undo_and_extension(
                state,
                prepared_extension,
                safety_meta(safety_thumbnail, mod_profile),
                |next| files.back_up(next),
            )?;
            fn64_abi::memory_rules::restore_fired_write_once_sequence_numbers(
                &meta.memory_rules_fired_sequences,
            );
            let not_persisted = files.persist(&loaded_saves).err();
            Ok(not_persisted.map(|error| error.to_string()))
        }

        /// After boot, surface any permanent lane blocker (host-kernel,
        /// unsupported peripheral) directly in the drawer.
        pub fn check_runtime_availability(&self) {
            if let Some(SaveBlocker::Unsupported(reason)) = fn64_abi::save_state::blocker() {
                self.board.set_unavailable(player_blocker_reason(reason));
            }
        }

        /// Refresh the current session's guest play time shown above the cards.
        pub fn refresh_play_time(&self) {
            self.board
                .set_live_play_time(fn64_abi::sim_time() / MASTER_CLOCK_HZ);
        }

        fn capture(
            &self,
        ) -> Result<
            (
                Vec<u8>,
                Option<fn64_session::save_states::ExtensionCheckpoint>,
            ),
            SaveStateError,
        > {
            if self.slots.uses_archive() {
                fn64_abi::save_state::capture_detached()
            } else {
                capture_session_with_extension()
            }
        }

        fn defer(&mut self, request: Request, thumbnail: &Option<Thumbnail>) -> bool {
            if !self.slots.uses_archive() {
                return false;
            }
            if self.pending_capture.is_some() {
                if matches!(request, Request::Load(_) | Request::AutoLoad) {
                    self.board.finish_transition();
                }
                self.board
                    .post("Waiting for the previous save request.".into(), true);
                return true;
            }
            let wait = CaptureWait::default();
            match wait.ready() {
                Ok(true) => return false,
                Ok(false) => {
                    if let Request::Save(slot) = request {
                        self.board
                            .set_pending_slot(Some((slot, PendingSlotOp::Saving)));
                    }
                    self.pending_capture = Some(PendingCapture {
                        wait,
                        request,
                        thumbnail: thumbnail.clone(),
                    });
                }
                Err(error) => self.capture_failed(error),
            }
            true
        }

        fn capture_failed(&self, error: SaveStateError) {
            self.board.set_pending_slot(None);
            self.board.finish_transition();
            let message = player_slot_error(&error);
            // On exit the window may no longer be there to display the notice.
            crate::runtime_log::error("save-state", &message);
            self.board.post(message, true);
        }

        fn interrupt_capture(&mut self) {
            if self.pending_capture.take().is_some() {
                self.capture_failed(SaveStateError::Unsupported(
                    "the session stopped before a clean frame could be saved",
                ));
            }
        }

        /// Run at a pump park. A successful restore starts a new timeline.
        pub fn poll_capture(&mut self) -> bool {
            let Some(pending) = self.pending_capture.take() else {
                return false;
            };
            match pending.wait.ready() {
                Ok(false) => self.pending_capture = Some(pending),
                Err(error) => self.capture_failed(error),
                Ok(true) => match pending.request {
                    Request::Save(slot) => self.save(slot, pending.thumbnail),
                    Request::Load(what) => return self.apply_restore(what, pending.thumbnail),
                    Request::AutoSave => {
                        self.save_auto(pending.thumbnail, false);
                    }
                    Request::AutoLoad => return self.load_auto(pending.thumbnail, false),
                },
            }
            false
        }

        fn recover(&self, slot: StateSlot) -> Result<String, StateFileError> {
            let slot = session_slot(slot);
            let source = self.slots.recovery_source(slot)?;
            let (output, partial) = archive::recover(&source, Some(self.slots.rom_sha256()))?;
            let name = self.slots.publish_recovery(slot, &output)?;
            let detail = if partial {
                " Some media could not be recovered."
            } else {
                ""
            };
            Ok(format!(
                "In-game save copied to {name}.{detail} Original unchanged."
            ))
        }

        /// Capture the session now and write it to `slot` in the background.
        pub fn save(&mut self, slot: StateSlot, thumbnail: Option<Thumbnail>) {
            self.finish();
            if self.defer(Request::Save(slot), &thumbnail) {
                return;
            }
            self.board
                .set_pending_slot(Some((slot, PendingSlotOp::Saving)));
            match self.capture() {
                Ok((payload, extension_checkpoint)) => {
                    let saved_at = SystemTime::now();
                    let play_time_secs = Some(fn64_abi::sim_time() / MASTER_CLOCK_HZ);
                    let meta = SlotMeta::from_system_time(
                        saved_at,
                        play_time_secs,
                        thumbnail.as_ref().map(Thumbnail::to_slot_thumbnail),
                    )
                    .with_live_memory_rules()
                    .with_mod_profile(self.slots.policy().mod_profile)
                    .with_extension_checkpoint(extension_checkpoint);
                    let board_slot = BoardSlot {
                        saved_at,
                        play_time_secs,
                        thumbnail,
                        loadable: true,
                        unloadable_reason: None,
                    };
                    let slots = self.slots.clone();
                    let write = move || slots.write_with_meta(session_slot(slot), &meta, &payload);
                    self.writer = Some((slot, board_slot, std::thread::spawn(write)));
                }
                Err(error) => {
                    self.board.set_pending_slot(None);
                    if let SaveStateError::Unsupported(reason) = error {
                        self.board.set_unavailable(player_blocker_reason(reason));
                    }
                    let msg = player_slot_error(&error);
                    self.report_failed("save", slot, &msg);
                }
            }
        }

        /// Every successful restore starts a separate guest clock timeline.
        pub fn restore(
            &mut self,
            request: Restore,
            thumbnail: Option<Thumbnail>,
            perf: &mut crate::perf::Recorder,
        ) -> bool {
            self.finish();
            let needs_capture = match request {
                Restore::Slot(slot) => {
                    use fn64_ui::couch::UnloadableReason;
                    let info = self.board.snapshot().slots[slot.index()].clone();
                    if info.as_ref().is_some_and(|slot| {
                        matches!(
                            slot.unloadable_reason,
                            Some(UnloadableReason::Development | UnloadableReason::Damaged)
                        )
                    }) {
                        self.board.finish_transition();
                        match self.recover(slot) {
                            Ok(message) => self.board.post(message, false),
                            Err(error) => self.report_failed("recover", slot, &error),
                        }
                        return false;
                    }
                    self.slots
                        .read_meta(session_slot(slot))
                        .and_then(|meta| check_save_state_policy(&meta, self.slots.policy()))
                        .is_ok()
                }
                Restore::Undo => !self.undo.is_empty(),
                Restore::Redo => self.undo.has_redo(),
            };
            if needs_capture && self.defer(Request::Load(request), &thumbnail) {
                return false;
            }
            let restored = self.apply_restore(request, thumbnail);
            if restored {
                perf.loaded();
            }
            restored
        }

        fn apply_restore(&mut self, request: Restore, thumbnail: Option<Thumbnail>) -> bool {
            match request {
                Restore::Slot(slot) => self.load(slot, thumbnail),
                Restore::Undo => self.undo_load(thumbnail),
                Restore::Redo => self.redo_load(thumbnail),
            }
        }

        /// Replace the session with `slot` after safety-capturing the current
        /// state onto the undo stack. `true` if it was replaced.
        fn load(&mut self, slot: StateSlot, safety_thumbnail: Option<Thumbnail>) -> bool {
            self.finish();
            self.board
                .set_pending_slot(Some((slot, PendingSlotOp::Loading)));
            let loaded = self.try_load(slot, safety_thumbnail);
            self.board.finish_transition();
            match &loaded {
                Ok(not_persisted) => {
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
                    let done = format!("Loaded {}", slot_name(slot));
                    if self.note_stored(&done, not_persisted.as_deref()) {
                        self.board.post(done, false);
                    }
                }
                Err(error) => {
                    if let Some(reason) = classify_slot_error(error.as_ref()) {
                        self.board.set_slot_unloadable(slot, reason);
                    }
                    let msg = player_slot_error(error.as_ref());
                    self.report_failed("load", slot, &msg);
                }
            }
            loaded.is_ok()
        }

        /// Step back to the newest safety snapshot this session can take, saving
        /// the replaced state for Redo. `true` if restored.
        fn undo_load(&mut self, safety_thumbnail: Option<Thumbnail>) -> bool {
            self.finish();
            self.board.set_undo_busy(true);
            let undone = self.try_undo(safety_thumbnail);
            self.board.finish_transition();
            self.report_step("undo", "Undid load", undone)
        }

        /// Step forward to the newest snapshot in the redo stack this session can
        /// take, saving the replaced state back onto the undo stack. `true` if
        /// restored.
        fn redo_load(&mut self, safety_thumbnail: Option<Thumbnail>) -> bool {
            self.finish();
            self.board.set_undo_busy(true);
            let redone = self.try_redo(safety_thumbnail);
            self.board.finish_transition();
            self.report_step("redo", "Redid load", redone)
        }

        fn report_step(
            &mut self,
            verb: &str,
            done: &str,
            result: Result<UndoOutcome, Box<dyn Error>>,
        ) -> bool {
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.board
                        .set_history_depths(self.undo.len(), self.undo.redo_len());
                    let msg = player_slot_error(error.as_ref());
                    self.board
                        .post(format!("Couldn't {verb} load: {msg}"), true);
                    return false;
                }
            };
            let can_undo = !self.undo.is_empty();
            let label = if verb == "undo" && !can_undo {
                "Back to pre-load state"
            } else {
                done
            };
            self.board.set_history_state(
                Some(BoardUndoBanner {
                    label: label.to_owned(),
                    can_undo,
                    can_redo: self.undo.has_redo(),
                    busy: false,
                }),
                self.undo.len(),
                self.undo.redo_len(),
            );
            self.refresh_play_time();

            let UndoOutcome {
                skipped_damaged,
                skipped_unrestorable,
                not_persisted,
                ..
            } = outcome;
            let plural = |count| if count == 1 { "" } else { "s" };
            if skipped_damaged > 0 {
                self.board.post(
                    format!(
                        "Skipped {skipped_damaged} damaged {verb} snapshot{} (left on disk); \
                         restored another state",
                        plural(skipped_damaged)
                    ),
                    true,
                );
            }
            if skipped_unrestorable > 0 {
                self.board.post(
                    format!(
                        "Skipped {skipped_unrestorable} {verb} snapshot{} that can't load with \
                         this version or these settings (left on disk); restored another state",
                        plural(skipped_unrestorable)
                    ),
                    true,
                );
            }
            if self.note_stored(done, not_persisted.as_deref())
                && skipped_damaged + skipped_unrestorable == 0
            {
                self.board.post(done.to_owned(), false);
            }
            true
        }

        /// Whether the save that `done` put in the game is in the player's save
        /// files. If not, warn for as long as that is so.
        fn note_stored(&self, done: &str, not_persisted: Option<&str>) -> bool {
            let Some(reason) = not_persisted else {
                self.board.clear_warning(Warning::LoadNotStored);
                return true;
            };
            eprintln!("[fn64-shell] ERROR: {done}, but its in-game save is not stored: {reason}");
            self.board.warn(
                Warning::LoadNotStored,
                format!("{done}, but its in-game save isn't in your save files yet."),
            );
            false
        }

        /// The game may have saved since, or the disk may be back.
        fn recheck_stored(&mut self) {
            if !self.board.has_warning(Warning::LoadNotStored) {
                self.fields_since_stored_check = 0;
                return;
            }
            self.fields_since_stored_check += 1;
            if self.fields_since_stored_check < STORED_CHECK_FIELDS {
                return;
            }
            self.fields_since_stored_check = 0;
            if self.player_save_files().hold_live_saves().is_ok() {
                self.board.clear_warning(Warning::LoadNotStored);
                self.board
                    .post("Your in-game save is in your save files now.".to_owned(), false);
            }
        }

        /// Report a finished background write. `true` if there was one. Call it
        /// once per field.
        pub fn poll(&mut self) -> bool {
            self.recheck_stored();
            let auto_done = self.poll_auto();
            let manual_done = self
                .writer
                .as_ref()
                .is_some_and(|(_, _, writer)| writer.is_finished());
            if manual_done {
                self.finish_manual();
            }
            auto_done || manual_done
        }

        /// Save and Leave can arrive in the same command drain, before another
        /// pump. Keep the original CaptureWait and check it before each advance.
        pub fn finish_on_exit<E>(
            &mut self,
            mut pump: impl FnMut() -> Result<(), E>,
        ) -> Result<bool, E> {
            let mut restored = self.poll_capture();
            while self.pending_capture.is_some() {
                if let Err(error) = pump() {
                    self.interrupt_capture();
                    self.finish();
                    return Err(error);
                }
                restored = self.poll_capture();
            }
            self.finish();
            Ok(restored)
        }

        /// Join writers between requests without advancing a pending capture.
        fn finish(&mut self) {
            self.finish_manual();
            let _ = self.finish_auto_within(AUTO_SAVE_EXIT_TIMEOUT);
        }

        fn finish_manual(&mut self) {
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
        ) -> Result<Option<String>, Box<dyn Error>> {
            let (meta, raw) = self.slots.read_with_meta(session_slot(slot))?;
            check_save_state_policy(&meta, self.slots.policy())?;
            let prepared_extension =
                prepare_extension_restore_from_meta(&meta, self.slots.policy())?;
            let state = LoadableState::decode(&raw)?;
            let loaded_saves = InGameSaves::of(&state);
            let mut files = self.player_save_files();
            state.check()?;
            files.check(&state)?;
            let mod_profile = self.slots.policy().mod_profile;
            self.undo.load_with_undo_and_extension(
                state,
                prepared_extension,
                safety_meta(safety_thumbnail, mod_profile),
                |next| files.back_up(next),
            )?;
            fn64_abi::memory_rules::restore_fired_write_once_sequence_numbers(
                &meta.memory_rules_fired_sequences,
            );
            let not_persisted = files.persist(&loaded_saves).err();
            Ok(not_persisted.map(|error| error.to_string()))
        }

        fn try_undo(
            &mut self,
            safety_thumbnail: Option<Thumbnail>,
        ) -> Result<UndoOutcome, Box<dyn Error>> {
            let files = self.player_save_files();
            let mod_profile = self.slots.policy().mod_profile;
            Ok(self
                .undo
                .undo_load(safety_meta(safety_thumbnail, mod_profile), files)?)
        }

        fn try_redo(
            &mut self,
            safety_thumbnail: Option<Thumbnail>,
        ) -> Result<UndoOutcome, Box<dyn Error>> {
            let files = self.player_save_files();
            let mod_profile = self.slots.policy().mod_profile;
            Ok(self
                .undo
                .redo_load(safety_meta(safety_thumbnail, mod_profile), files)?)
        }

        fn player_save_files(&self) -> PlayerSaveFiles {
            PlayerSaveFiles {
                cartridge_save: self.cartridge_save.clone(),
                controller_pak: self.controller_pak.clone(),
                backups: Vec::new(),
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

    fn other_versions_note(count: usize) -> Option<String> {
        let (steps, still) = match count {
            0 => return None,
            1 => ("1 Undo/Redo step was".to_owned(), "It's"),
            _ => (format!("{count} Undo/Redo steps were"), "They're"),
        };
        Some(format!(
            "{steps} made by another version of fn64 and can't load here. {still} still on disk."
        ))
    }

    fn safety_meta(
        thumbnail: Option<Thumbnail>,
        mod_profile: Option<ModProfileStatePolicy>,
    ) -> SlotMeta {
        SlotMeta {
            saved_at_unix_ms: None,
            play_time_secs: None,
            thumbnail: thumbnail.as_ref().map(Thumbnail::to_slot_thumbnail),
            ..SlotMeta::default()
        }
        .with_live_memory_rules()
        .with_mod_profile(mod_profile)
    }

    /// The cartridge `.sav` and, unless the game runs without one, the port 1
    /// Controller Pak image.
    ///
    /// Dropped before [`SaveFiles::persist`], it puts back every backup that it
    /// replaced: the load they were made for did not happen.
    struct PlayerSaveFiles {
        cartridge_save: PathBuf,
        controller_pak: Weak<ControllerPakFile>,
        backups: Vec<PublishedBackup>,
    }

    impl PlayerSaveFiles {
        /// The pak file `next` loads into. `None` if neither it nor the session,
        /// which has the same accessory, uses one; a pak that is out of the slot
        /// is not touched by the load.
        fn pak_for(&self, next: &LoadableState) -> io::Result<Option<Rc<ControllerPakFile>>> {
            if next.controller_pak_image(0).is_none() {
                return Ok(None);
            }
            self.controller_pak.upgrade().map(Some).ok_or_else(|| {
                io::Error::other("this game's Controller Pak has no save file to load into")
            })
        }

        /// Both backups, finished under names of their own.
        fn prepare_backups(&self, next: &LoadableState) -> io::Result<Vec<PreparedBackup>> {
            let mut prepared = Vec::new();
            if let Some(pak) = self.pak_for(next)? {
                pak.flush_port_one()?;
                let current = pak.read_image()?;
                let image = next.controller_pak_image(0);
                prepared.extend(PreparedBackup::new(
                    pak.folder(),
                    pak.name(),
                    current,
                    image,
                )?);
            }
            fn64_abi::flush_save()?;
            prepared.extend(PreparedBackup::of_file(
                &self.cartridge_save,
                next.cartridge_save(),
            )?);
            Ok(prepared)
        }

        /// The files hold what the session holds now, whether that is the loaded
        /// save or one the game made since.
        fn hold_live_saves(&self) -> io::Result<()> {
            fn64_abi::flush_save()?;
            let pak = self.controller_pak.upgrade();
            if let Some(pak) = &pak {
                pak.flush_port_one()?;
            }
            let (cartridge, image) = fn64_abi::save_state::live_saves();
            if let Some(cartridge) = &cartridge {
                holds_cartridge_save(&self.cartridge_save, cartridge)?;
            }
            match pak {
                Some(pak) if image.is_some() && pak.read_image()? != image => {
                    Err(io::Error::other("the Controller Pak file differs"))
                }
                _ => Ok(()),
            }
        }
    }

    impl SaveFiles for PlayerSaveFiles {
        type Error = io::Error;

        fn check(&mut self, next: &LoadableState) -> io::Result<()> {
            if let Some(pak) = self.pak_for(next)? {
                pak.read_image()?;
            }
            Ok(())
        }

        /// Everything that can fail without touching an older backup comes
        /// before the first one is replaced.
        fn back_up(&mut self, next: &LoadableState) -> io::Result<()> {
            // An earlier attempt at another state came to nothing.
            self.backups.clear();
            for backup in self.prepare_backups(next)? {
                #[cfg(test)]
                if tests::fails_to_publish(self.backups.len()) {
                    return Err(io::Error::other("the disk is full"));
                }
                self.backups.push(backup.publish()?);
            }
            // Writing them took a while, and the load comes next.
            self.check(next)
        }

        /// Succeeds only if the files, read back, hold exactly `restored`.
        fn persist(&mut self, restored: &InGameSaves) -> io::Result<()> {
            for backup in self.backups.drain(..) {
                backup.keep();
            }
            fn64_abi::flush_save()?;
            if let Some(cartridge) = &restored.cartridge {
                holds_cartridge_save(&self.cartridge_save, cartridge)?;
            }
            let [port_one, other_ports @ ..] = &restored.controller_paks;
            if other_ports.iter().any(Option::is_some) {
                return Err(io::Error::other(
                    "only the port 1 Controller Pak has a save file",
                ));
            }
            let Some(image) = port_one else {
                return Ok(());
            };
            let Some(pak) = self.controller_pak.upgrade() else {
                return Err(io::Error::other(
                    "the Controller Pak is turned off for this game",
                ));
            };
            pak.flush_port_one()?;
            // The flush skips a pak the session counts as unchanged, but a new
            // one may have no file yet. This also proves the file is the image.
            pak.write_image(image)
        }
    }

    fn holds_cartridge_save(file: &Path, cartridge: &[u8]) -> io::Result<()> {
        match std::fs::read(file) {
            Ok(on_disk) if on_disk == cartridge => Ok(()),
            // An erased chip gets its file at the first write.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && cartridge.iter().all(|byte| *byte == 0xFF) =>
            {
                Ok(())
            }
            Ok(_) => Err(io::Error::other("the cartridge save file differs")),
            Err(error) => Err(error),
        }
    }

    fn classify_state_file_error(error: &StateFileError) -> fn64_ui::couch::UnloadableReason {
        use fn64_ui::couch::UnloadableReason;
        match error {
            StateFileError::OtherFormat { .. } => UnloadableReason::OlderVersion,
            StateFileError::Development => UnloadableReason::Development,
            StateFileError::NewerVersion { .. } => UnloadableReason::NewerVersion,
            StateFileError::MemoryRulesMismatch => UnloadableReason::DifferentCheats,
            StateFileError::ModProfileMismatch => UnloadableReason::DifferentModProfile,
            StateFileError::ExtensionMismatch | StateFileError::ExtensionMetadataRequired => {
                UnloadableReason::DifferentExtension
            }
            StateFileError::OtherRom => UnloadableReason::DifferentGame,
            StateFileError::Damaged | StateFileError::NotAState => UnloadableReason::Damaged,
            _ => UnloadableReason::Incompatible,
        }
    }

    fn player_slot_error(error: &(dyn Error + 'static)) -> String {
        if let Some(file_err) = error.downcast_ref::<StateFileError>() {
            match file_err {
                StateFileError::OtherFormat { .. }
                | StateFileError::MemoryRulesMismatch
                | StateFileError::ModProfileMismatch
                | StateFileError::ExtensionMismatch
                | StateFileError::OtherRom
                | StateFileError::Damaged
                | StateFileError::NotAState => {
                    return classify_state_file_error(file_err).player_note().to_owned();
                }
                _ => {}
            }
        }
        if let Some(state_err) = error.downcast_ref::<SaveStateError>() {
            match state_err {
                SaveStateError::Incompatible(detail)
                    if detail.contains("format") || detail.contains("version") =>
                {
                    return OLDER_FN64_STATE_NOTE.to_owned();
                }
                SaveStateError::Unsupported(raw) if raw.contains("catalog lane") => {
                    return player_blocker_reason(raw);
                }
                _ => {}
            }
        }
        if let Some(undo_err) =
            error.downcast_ref::<fn64_session::save_states::UndoLoadError<io::Error>>()
        {
            if let fn64_session::save_states::UndoLoadError::Restore(
                SaveStateError::Incompatible(detail),
            ) = undo_err
            {
                if detail.contains("format") || detail.contains("version") {
                    return OLDER_FN64_STATE_NOTE.to_owned();
                }
            }
        }
        let text = error.to_string();
        if text.contains("catalog lane") {
            return player_blocker_reason(&text);
        }
        text
    }

    fn classify_slot_error(
        error: &(dyn Error + 'static),
    ) -> Option<fn64_ui::couch::UnloadableReason> {
        use fn64_ui::couch::UnloadableReason;
        if let Some(file_err) = error.downcast_ref::<StateFileError>() {
            return matches!(
                file_err,
                StateFileError::NotAState
                    | StateFileError::OtherFormat { .. }
                    | StateFileError::Development
                    | StateFileError::NewerVersion { .. }
                    | StateFileError::OtherRom
                    | StateFileError::MemoryRulesMismatch
                    | StateFileError::ModProfileMismatch
                    | StateFileError::ExtensionMismatch
                    | StateFileError::Damaged
            )
            .then(|| classify_state_file_error(file_err));
        }
        if let Some(state_err) = error.downcast_ref::<SaveStateError>() {
            return match state_err {
                SaveStateError::Malformed(_) => Some(UnloadableReason::Damaged),
                SaveStateError::Incompatible(detail)
                    if detail.contains("format") || detail.contains("version") =>
                {
                    Some(UnloadableReason::OlderVersion)
                }
                SaveStateError::Incompatible(_) => Some(UnloadableReason::Incompatible),
                _ => None,
            };
        }
        if let Some(undo_err) =
            error.downcast_ref::<fn64_session::save_states::UndoLoadError<io::Error>>()
        {
            return match undo_err {
                fn64_session::save_states::UndoLoadError::Restore(
                    SaveStateError::Malformed(_),
                ) => Some(UnloadableReason::Damaged),
                fn64_session::save_states::UndoLoadError::Restore(
                    SaveStateError::Incompatible(detail),
                ) if detail.contains("format") || detail.contains("version") => {
                    Some(UnloadableReason::OlderVersion)
                }
                fn64_session::save_states::UndoLoadError::Restore(
                    SaveStateError::Incompatible(_),
                ) => Some(UnloadableReason::Incompatible),
                _ => None,
            };
        }
        None
    }

    fn summaries_to_board_slots(
        slots: &StateSlots,
        summaries: [Option<SlotSummary>; 4],
    ) -> [Option<BoardSlot>; 4] {
        let live_rules = fn64_abi::memory_rules::active_simulation_rules_digest();
        let mut iter = summaries.into_iter();
        StateSlot::ALL.map(|slot| {
            let summary = iter.next().flatten()?;
            let unloadable_reason = if summary.loadable {
                None
            } else {
                let reason = match slots.read_meta(session_slot(slot)) {
                    Ok(meta) => validate_slot_meta_policy(&meta, live_rules, slots.policy())
                        .and_then(|()| {
                            validate_extension_checkpoint_policy(
                                meta.extension_checkpoint.as_ref(),
                                slots.policy().extension_digest,
                                true,
                            )
                        })
                        .err()
                        .map(|err| classify_state_file_error(&err))
                        .unwrap_or(fn64_ui::couch::UnloadableReason::Damaged),
                    Err(err) => classify_state_file_error(&err),
                };
                Some(reason)
            };
            Some(BoardSlot {
                saved_at: summary.meta.saved_at().unwrap_or(SystemTime::UNIX_EPOCH),
                play_time_secs: summary.meta.play_time_secs,
                thumbnail: summary
                    .meta
                    .thumbnail
                    .as_ref()
                    .map(Thumbnail::from_slot_thumbnail),
                loadable: summary.loadable,
                unloadable_reason,
            })
        })
    }

    fn session_slot(slot: StateSlot) -> fn64_session::save_states::StateSlot {
        fn64_session::save_states::StateSlot::ALL[slot.index()]
    }

    /// A finished pre-load backup, and a copy of the one it is to replace. The
    /// player's own files are as they were.
    struct PreparedBackup {
        dir: PinnedDir,
        name: OsString,
        next: Staged,
        current: Vec<u8>,
        older: Option<(Staged, Vec<u8>)>,
    }

    impl PreparedBackup {
        /// Back up `current`, what the player's save `file` holds, if
        /// `replacement` differs from it. Loading twice in a row therefore keeps
        /// the first backup.
        fn new(
            dir: &PinnedDir,
            file: &OsStr,
            current: Option<Vec<u8>>,
            replacement: Option<&[u8]>,
        ) -> io::Result<Option<Self>> {
            let (Some(current), Some(replacement)) = (current, replacement) else {
                return Ok(None);
            };
            if current == replacement {
                return Ok(None);
            }
            let mut name = file.to_owned();
            name.push(BACKUP_SUFFIX);
            // A process that stopped in the middle of a load left these. The
            // save-state lock says that no other load is running.
            dir.remove_stages(|target| target == name)?;
            dir.require_spelling(&name)?;
            let older = match dir.read(&name, Access::Read)? {
                Some((older, _)) if older == current => return Ok(None),
                Some((older, _)) => Some((dir.stage(&name, &older, None)?, older)),
                None => None,
            };
            Ok(Some(Self {
                next: dir.stage(&name, &current, None)?,
                dir: dir.clone(),
                name,
                current,
                older,
            }))
        }

        fn of_file(file: &Path, replacement: Option<&[u8]>) -> io::Result<Option<Self>> {
            let folder = file.parent().unwrap_or(Path::new("."));
            let dir = match PinnedDir::open(folder) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                dir => dir?,
            };
            let name = file.file_name().expect("a save path names a file");
            let current = dir.read(name, Access::Read)?.map(|(bytes, _)| bytes);
            Self::new(&dir, name, current, replacement)
        }

        fn publish(self) -> io::Result<PublishedBackup> {
            let (older, expected) = self.older.unzip();
            // Kept first: when this backup has the name and the folder then
            // takes no more changes, the older one can no longer be renamed.
            let older = older
                .map(|older| keep_older(&self.dir, &self.name, older))
                .transpose()?;
            if let Err(error) = self.next.publish(&self.name, expected.as_deref()) {
                older.into_iter().for_each(Staged::discard);
                return Err(error);
            }
            let published = PublishedBackup {
                dir: self.dir,
                name: self.name,
                current: self.current,
                older,
                undo_on_drop: true,
            };
            published.dir.sync()?;
            Ok(published)
        }
    }

    /// Name `older` so that no cleanup removes it, until the load is settled.
    fn keep_older(dir: &PinnedDir, name: &OsStr, mut older: Staged) -> io::Result<Staged> {
        let mut number = 1_u32;
        loop {
            let mut kept = name.to_owned();
            kept.push(format!(".kept-{number}"));
            match older.keep_as(&kept) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    number = number.checked_add(1).ok_or(error)?;
                }
                Err(error) => return Err(error),
                Ok(()) => break,
            }
        }
        match dir.sync() {
            Ok(()) => Ok(older),
            Err(error) => {
                older.discard();
                Err(error)
            }
        }
    }

    /// A pre-load backup under its own name. Unless it is kept, dropping it
    /// brings back the one from before, or else leaves that under the name from
    /// [`keep_older`].
    struct PublishedBackup {
        dir: PinnedDir,
        name: OsString,
        current: Vec<u8>,
        older: Option<Staged>,
        undo_on_drop: bool,
    }

    impl PublishedBackup {
        fn keep(mut self) {
            self.undo_on_drop = false;
            self.older.take().into_iter().for_each(Staged::discard);
        }

        fn undo(&mut self) -> io::Result<()> {
            match self.older.take() {
                Some(older) => {
                    let kept = older.path();
                    older
                        .publish(&self.name, Some(&self.current))
                        .map_err(|error| {
                            io::Error::other(format!(
                                "{error}; the older backup is kept as {}",
                                kept.display()
                            ))
                        })?;
                }
                None => {
                    self.dir.require_holds(&self.name, &self.current)?;
                    self.dir.remove(&self.name)?;
                }
            }
            self.dir.sync()
        }
    }

    impl Drop for PublishedBackup {
        fn drop(&mut self) {
            if !self.undo_on_drop {
                return;
            }
            if let Err(error) = self.undo() {
                eprintln!(
                    "[fn64-shell] ERROR: cannot bring back {}: {error}",
                    self.dir.path().join(&self.name).display()
                );
            }
        }
    }

    #[cfg(test)]
    mod tests {
        mod faults;
        mod lock;
        mod random;
        mod recovery;
        mod v26;

        use super::*;
        use fn64_session::save_states::write_atomically;
        use std::cell::Cell;

        thread_local! {
            /// How many backups of one load get their name before the disk is full.
            static BACKUPS_LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
            /// What happens elsewhere once this many backups of a load have their
            /// name and the next is written but has none.
            static MEANWHILE: Cell<Option<(usize, Box<dyn FnOnce()>)>> = const { Cell::new(None) };
        }

        pub(super) fn fails_to_publish(published: usize) -> bool {
            match MEANWHILE.take() {
                Some((after, act)) if after == published => act(),
                other => MEANWHILE.set(other),
            }
            published >= BACKUPS_LEFT.get()
        }

        fn back_up_file(save: &Path, replacement: Option<&[u8]>) -> io::Result<()> {
            if let Some(prepared) = PreparedBackup::of_file(save, replacement)? {
                prepared.publish()?.keep();
            }
            Ok(())
        }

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
                crate::controller_pak::tests::open_released(pak_dir, rom_sha_hex)
                    .expect("open controller pak");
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
            write_eeprom_with(fn64_abi::osEepromLongWrite_recomp, bytes);
        }

        type EepromWrite = unsafe extern "C" fn(*mut u8, *mut fn64_abi::RecompContext);

        fn write_eeprom_with(write: EepromWrite, bytes: [u8; 8]) {
            let mut buffer = [0u32; 2];
            for (word, chunk) in buffer.iter_mut().zip(bytes.chunks_exact(4)) {
                *word = u32::from_be_bytes(chunk.try_into().unwrap());
            }
            let mut ctx = fn64_abi::RecompContext::zeroed();
            ctx.r6 = 0xffff_ffff_8000_0000;
            ctx.r7 = 8;
            // SAFETY: reads one 8-byte EEPROM block from `buffer`.
            unsafe { write(buffer.as_mut_ptr().cast(), &mut ctx) };
            assert_eq!(ctx.r2, 0);
        }

        #[test]
        fn a_backup_is_taken_only_when_a_load_would_change_the_save() {
            let dir = tempfile::tempdir().expect("temp dir");
            let save = dir.path().join("game.sav");
            let backup = dir.path().join("game.sav.pre-load.bak");
            back_up_file(&save, Some(b"state")).expect("no save yet");
            assert!(!backup.exists());

            std::fs::write(&save, b"player").expect("write save");
            back_up_file(&save, Some(b"player")).expect("same bytes");
            back_up_file(&save, None).expect("the state holds no save");
            assert!(!backup.exists());
            back_up_file(&save, Some(b"state")).expect("different bytes");
            assert_eq!(std::fs::read(&backup).expect("backup"), b"player");

            // The load wrote its bytes; a second load keeps the real backup.
            std::fs::write(&save, b"state").expect("loaded save");
            back_up_file(&save, Some(b"state")).expect("second load");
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
            on_shell_session_thread(|| {
                let rig = Rig::new(0x83);
                let mut ring = UndoRing::open(rig.slots.undo_dir(), rig.slots.rom_sha256());
                ring.push(SlotMeta::default(), &capture_session().expect("progress"))
                    .expect("push");

                let snap = rig.open().board().snapshot();
                assert_eq!(snap.undo_depth, 1);
                assert_eq!(snap.redo_depth, 0);
                let banner = snap
                    .undo_banner
                    .expect("restart with an undo copy on disk must offer Undo");
                assert_eq!(banner.label, "Before your last load");
                assert!(banner.can_undo);
                assert!(!banner.can_redo);
                assert!(!banner.busy);
            });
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
                assert_eq!(
                    std::fs::read(&save_path).expect("save after load")[..8],
                    SAVE_1
                );

                // Simulate restart with the safety copy on disk: new SaveStates
                // must offer "Before your last load / Undo" and actually restore live_state.
                let mut restarted =
                    SaveStates::new(slots.clone(), save_path.clone(), Rc::downgrade(&pak_file));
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

                // Switch live save device to EEPROM 16K: the state no longer fits
                // and is refused before anything is staged.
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
                let damaged_path = slots.undo_dir().join("undo-2.checkpoint");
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

        /// Stands for the Controller Pak byte of a state without one.
        const NO_PAK: u8 = 0xee;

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
                Self {
                    _dir: dir,
                    tag,
                    slots,
                    save,
                    pak,
                }
            }

            fn open(&self) -> SaveStates {
                SaveStates::new(
                    self.slots.clone(),
                    self.save.clone(),
                    Rc::downgrade(&self.pak),
                )
            }

            /// Quit and start again: a new guest boots from the save files.
            fn restart(&mut self, states: SaveStates) -> SaveStates {
                drop(states);
                fn64_abi::flush_save().expect("flush at exit");
                let _ = fn64_abi::teardown_and_reset_session();
                let saves = self.save.parent().unwrap().to_owned();
                // Releases the open pak file's lock before the same file opens again.
                std::fs::create_dir_all(saves.join("parked")).expect("parked dir");
                self.pak = Rc::new(
                    ControllerPakFile::open(&saves.join("parked"), &"ff".repeat(32))
                        .expect("parked pak")
                        .0,
                );
                self.pak =
                    boot_shell_guest(&self.save, &saves, &format!("{:02x}", self.tag).repeat(32));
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
                let payload = fn64_session::save_states::decode_file(self.slots.rom_sha256(), &raw)
                    .expect("intact history file");
                save_in(&payload)
            }
        }

        /// Quit and start again with the Controller Pak turned off.
        fn restart_without_pak(rig: &Rig, states: SaveStates) -> SaveStates {
            drop(states);
            fn64_abi::flush_save().expect("flush at exit");
            let _ = fn64_abi::teardown_and_reset_session();
            let installed = synthetic_shell_kernel().install();
            fn64_session::configure_interactive_observation();
            fn64_abi::set_save(Box::new(
                fn64_runtime::FileSaveStorage::open_for_device(
                    &rig.save,
                    fn64_runtime::SaveType::Eeprom4k,
                )
                .expect("open save file"),
            ));
            installed
                .start(fn64_session::StartOptions::default())
                .expect("start synthetic guest");
            play(8);
            SaveStates::new(rig.slots.clone(), rig.save.clone(), Weak::new())
        }

        fn play(steps: usize) {
            for _ in 0..steps {
                assert!(fn64_abi::run_one_step());
            }
        }

        #[test]
        fn perf_only_successful_restores_start_a_new_segment() {
            on_shell_session_thread(|| {
                let rig = Rig::new(0x73);
                let mut states = rig.open();
                let mut perf = crate::perf::Recorder::new(crate::netplay::ExecutionLane::Dynamic, None);
                assert!(!states.restore(Restore::Undo, None, &mut perf));
                assert_eq!(perf.load_count(), 0);
                states.save(StateSlot::One, None);
                states.finish();
                play(6);
                let later = fn64_abi::emulated_now();
                assert!(states.restore(Restore::Slot(StateSlot::One), None, &mut perf));
                assert!(fn64_abi::emulated_now() < later);
                assert_eq!(perf.load_count(), 1);
                assert!(states.restore(Restore::Undo, None, &mut perf));
                assert_eq!(fn64_abi::emulated_now(), later);
                assert_eq!(perf.load_count(), 2);
                assert!(states.restore(Restore::Redo, None, &mut perf));
                assert_eq!(perf.load_count(), 3);
            });
        }

        fn save_in(payload: &[u8]) -> InGameSave {
            let state = LoadableState::decode(payload).expect("decode state");
            let cartridge = state.cartridge_save().expect("cartridge save")[..8]
                .try_into()
                .unwrap();
            (
                cartridge,
                state.controller_pak_image(0).map_or(NO_PAK, |pak| pak[1]),
            )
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
                let held: Vec<InGameSave> = rig
                    .history_files()
                    .iter()
                    .map(|path| rig.history_file_save(path))
                    .collect();
                assert!(
                    held.contains(&NEWEST),
                    "no history file holds the newest save: {held:?}"
                );
                let snap = states.board().snapshot();
                assert_eq!((snap.undo_depth, snap.redo_depth), (2, 0));

                // The loaded state's in-game save is the active one, also after a restart.
                states = rig.restart(states);
                assert_eq!(rig.save_on_disk(), SLOT);
                assert_eq!(
                    save_in(&capture_session().expect("live after restart")),
                    SLOT
                );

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

        #[test]
        fn atomic_slot_and_auto_save_persist_thumbnails_without_clobbering_manual_slots() {
            on_shell_session_thread(|| {
                let rig = Rig::new(0x91);
                let mut states = rig.open();

                let slot_rgba = vec![0x3c; crate::save_preview::THUMBNAIL_RGBA_LEN];
                let auto_rgba = vec![0xa5; crate::save_preview::THUMBNAIL_RGBA_LEN];
                let slot_thumb = Thumbnail::from_rgba(slot_rgba.clone()).expect("slot thumb");
                let auto_thumb = Thumbnail::from_rgba(auto_rgba.clone()).expect("auto thumb");

                // Save manual Slot 1 with thumbnail + in-game save.
                rig.save_in_game((*b"manual01", 10));
                states.save(StateSlot::One, Some(slot_thumb));
                states.finish();
                let manual_bytes_before =
                    std::fs::read(rig.slots.path(fn64_session::save_states::StateSlot::One))
                        .expect("slot 1 on disk");

                // Advance and write Auto-Save off the session thread with its own thumbnail.
                rig.save_in_game((*b"autosav1", 20));
                let auto_state_payload = capture_session().expect("capture before auto-save");
                assert!(states.save_auto(Some(auto_thumb), false));
                assert!(states.finish_auto_within(Duration::from_secs(5)));
                let auto_path = states.auto_save_path().expect("unconfined auto-save path");
                assert!(auto_path.ends_with(AUTO_SAVE_FILE_NAME));
                assert!(auto_path.is_file());

                // Manual Slot 1 bytes are untouched; no leftover staged .tmp files exist.
                assert_eq!(
                    std::fs::read(rig.slots.path(fn64_session::save_states::StateSlot::One))
                        .expect("slot 1 after auto-save"),
                    manual_bytes_before
                );
                let rom_dir = auto_path.parent().unwrap().to_path_buf();
                let leftover_tmp = std::fs::read_dir(&rom_dir)
                    .expect("rom dir")
                    .filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                    .count();
                assert_eq!(leftover_tmp, 0, "atomic writes must leave zero .tmp files");

                // Reopen fresh SaveStates: both Slot 1 and Auto-Save thumbnails reload intact.
                let mut reopened = rig.open();
                let reloaded_slot1 = reopened.board().snapshot().slots[0]
                    .clone()
                    .expect("slot 1 summary");
                assert!(reloaded_slot1.loadable);
                assert_eq!(
                    reloaded_slot1.thumbnail.as_ref().expect("slot 1 thumb").rgba(),
                    slot_rgba.as_slice()
                );
                let reloaded_auto = reopened.board().auto_save().expect("auto-save summary");
                assert!(reloaded_auto.loadable);
                assert_eq!(
                    reloaded_auto.thumbnail.as_ref().expect("auto thumb").rgba(),
                    auto_rgba.as_slice()
                );

                // Mutate live state, then Load Auto-Save and verify bit-exact restore + Undo!
                rig.save_in_game((*b"later999", 30));
                assert!(reopened.load_auto(None, false));
                assert_eq!(capture_session().expect("restored auto"), auto_state_payload);
                assert_eq!(rig.save_on_disk(), (*b"autosav1", 20));
                assert_eq!(reopened.board().snapshot().undo_depth, 1);

                // Online matches must refuse both save_auto and load_auto honestly,
                // and refused load_auto must release any claimed transition slot.
                assert!(!reopened.save_auto(None, true));
                assert!(reopened.board().try_begin_transition(None));
                assert!(!reopened.load_auto(None, true));
                assert!(
                    reopened.board().try_begin_transition(None),
                    "refused online load_auto must release pending transition lock"
                );
                reopened.board().finish_transition();
            });
        }

        #[test]
        fn mounted_digest_is_stable_across_external_file_edits() {
            use crate::cartridge_file::{CartridgeFile, MountedCartridge};
            use fn64_runtime::{
                bounded_input_loopback, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
                NetplaySessionId, SaveStorage as _, SaveType,
            };
            on_shell_session_thread(|| {
                let rig = Rig::new(43);
                let file = CartridgeFile::open(&rig.save, SaveType::Eeprom4k).unwrap();
                let mut mounted = MountedCartridge::file(file);
                fn64_abi::set_save(Box::new(mounted.clone()));
                let id = NetplaySessionId::from_bytes([42; 16]);
                let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
                let first = ControllerPollOrdinal::ZERO;
                let (_ingress, source) =
                    bounded_input_loopback(id, ports, std::num::NonZeroUsize::MIN, first).unwrap();
                let _gate = fn64_abi::AuthoritativeControllerInput::install(
                    Box::new(source), id, ports, first,
                ).unwrap();
                let before = fn64_abi::simulation_state_digest().unwrap();
                std::fs::write(&rig.save, [17; 512]).unwrap();
                assert_eq!(fn64_abi::simulation_state_digest().unwrap(), before);
                mounted.write_from(0, &[34; 8]);
                assert_ne!(fn64_abi::simulation_state_digest().unwrap(), before);
            });
        }

        #[test]
        fn future_and_damaged_archives_are_preserved_in_manual_and_auto_slots() {
            use fn64_ui::couch::UnloadableReason;
            use sha2::Digest;
            let root = tempfile::tempdir().unwrap();
            let future =
                include_bytes!("../../fn64-save-format/fixtures/v99_future_machine.fn64save");
            let rom = sha2::Sha256::digest(b"fn64-synthetic-test-cartridge-v1").into();
            let slots = StateSlots::new(root.path(), rom).with_archive(&Desktop);
            let slot = session_slot(StateSlot::One);
            let auto = AutoSaveSlot::from_slots(&slots, false).unwrap();
            let valid = include_bytes!("../../fn64-save-format/fixtures/v26_state_basic.fn64save");
            let (meta, owners) = Desktop.decode(rom, valid).unwrap();
            std::fs::create_dir_all(slots.path(slot).parent().unwrap()).unwrap();
            for (bytes, reason) in [
                (future.as_slice(), UnloadableReason::NewerVersion),
                (b"damaged".as_slice(), UnloadableReason::Damaged),
            ] {
                for path in [slots.path(slot), auto.path()] {
                    std::fs::write(&path, bytes).unwrap();
                }
                for error in [
                    slots.read_with_meta(slot).unwrap_err(),
                    slots.write_with_meta(slot, &meta, &owners).unwrap_err(),
                    auto.read_with_meta().unwrap_err(),
                    auto.write_with_meta(&meta, &owners).unwrap_err(),
                ] {
                    assert_eq!(classify_state_file_error(&error), reason);
                }
                assert_eq!(std::fs::read(slots.path(slot)).unwrap(), bytes);
                assert_eq!(std::fs::read(auto.path()).unwrap(), bytes);
            }
        }

        #[test]
        fn confined_and_missing_dir_refuse_auto_save_without_touching_cwd() {
            // Missing or "." directory is rejected cleanly by AutoSaveSlot::try_new.
            assert!(AutoSaveSlot::try_new(
                PathBuf::new(),
                [0x92; 32],
                SaveStatePolicy::default()
            )
            .is_none());
            assert!(AutoSaveSlot::try_new(
                PathBuf::from("."),
                [0x92; 32],
                SaveStatePolicy::default()
            )
            .is_none());

            // Confined StateSlots refuse auto-save with honest board reason and zero writes.
            on_shell_session_thread(|| {
                let rig = Rig::new(0x92);
                assert!(AutoSaveSlot::from_slots(&rig.slots, true).is_none());

                let mut confined = SaveStates::new_inner(
                    rig.slots.clone(),
                    rig.save.clone(),
                    Rc::downgrade(&rig.pak),
                    true,
                    None,
                );
                assert!(confined.auto_save_path().is_none());
                assert!(confined.board().auto_save_unavailable_reason().is_some());
                assert!(confined.board().auto_save().is_none());
                assert!(!confined.save_auto(None, false));
                assert!(confined.board().try_begin_transition(None));
                assert!(!confined.load_auto(None, false));
                assert!(
                    confined.board().try_begin_transition(None),
                    "refused confined load_auto must release pending transition lock"
                );
                confined.board().finish_transition();
                assert!(
                    !Path::new(AUTO_SAVE_FILE_NAME).exists(),
                    "confined refusal must never fall back to writing in cwd"
                );
                assert!(
                    !rig.slots
                        .undo_dir()
                        .parent()
                        .unwrap()
                        .join(AUTO_SAVE_FILE_NAME)
                        .exists(),
                    "confined refusal must not write unconfined auto.fn64save"
                );
            });
        }
        #[test]
        fn unloadable_save_state_reasons_are_classified_honestly() {
            use fn64_ui::couch::UnloadableReason;
            assert_eq!(
                classify_state_file_error(&StateFileError::OtherFormat { found: 99 }),
                UnloadableReason::OlderVersion
            );
            assert_eq!(
                classify_state_file_error(&StateFileError::MemoryRulesMismatch),
                UnloadableReason::DifferentCheats
            );
            assert_eq!(
                classify_state_file_error(&StateFileError::ModProfileMismatch),
                UnloadableReason::DifferentModProfile
            );
            assert_eq!(
                classify_state_file_error(&StateFileError::ExtensionMismatch),
                UnloadableReason::DifferentExtension
            );
            assert_eq!(
                classify_state_file_error(&StateFileError::OtherRom),
                UnloadableReason::DifferentGame
            );
            assert_eq!(
                classify_state_file_error(&StateFileError::Damaged),
                UnloadableReason::Damaged
            );
            assert_eq!(
                classify_state_file_error(&StateFileError::NotAState),
                UnloadableReason::Damaged
            );
            assert_eq!(
                player_slot_error(&StateFileError::MemoryRulesMismatch),
                "Made with different cheats. Your in-game save is safe."
            );
            assert_eq!(
                player_slot_error(&StateFileError::Damaged),
                "Save state file is damaged. Your in-game save is safe."
            );
            assert_eq!(
                player_slot_error(&StateFileError::OtherRom),
                "Belongs to a different game. Your in-game save is safe."
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_save_scheduler_enforces_interval_exit_toggle_and_offline_only_gating() {
        let start = Instant::now();
        let mut sched = AutoSaveScheduler::default();
        assert!(sched.is_enabled());
        assert_eq!(sched.interval(), AUTO_SAVE_INTERVAL);
        assert!(sched.should_auto_save_on_exit(false));
        assert!(!sched.should_auto_save_on_exit(true));

        // First tick anchors without firing immediately on frame 0.
        assert!(!sched.should_auto_save_tick(start, false));
        assert!(!sched.should_auto_save_tick(start + Duration::from_secs(299), false));
        // Online match suppresses even past the 5-minute mark.
        assert!(!sched.should_auto_save_tick(start + Duration::from_secs(300), true));
        // Offline at 5 minutes fires once and resets the interval.
        assert!(sched.should_auto_save_tick(start + Duration::from_secs(300), false));
        assert!(!sched.should_auto_save_tick(start + Duration::from_secs(599), false));
        assert!(sched.should_auto_save_tick(start + Duration::from_secs(600), false));

        // Disabling turns off both periodic and on-exit auto-save cleanly.
        sched.set_enabled(false);
        assert!(!sched.is_enabled());
        assert!(!sched.should_auto_save_on_exit(false));
        assert!(!sched.should_auto_save_tick(start + Duration::from_secs(1200), false));
    }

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

    #[cfg(fn64_runtime_rom)]
    #[test]
    fn catalog_lane_blocker_is_translated_to_player_friendly_message() {
        let translated = player_blocker_reason("this program does not run in the catalog lane");
        assert!(!translated.contains("catalog lane"), "{translated}");
        assert!(translated.contains("Your in-game save is safe."), "{translated}");
        assert_eq!(
            OLDER_FN64_STATE_NOTE,
            "Made with an older fn64. Your in-game save is safe."
        );
    }
}
