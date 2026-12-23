//! On-disk Undo / Redo Load history that never drops an in-game save.
//!
//! Safety capture runs inside [`super::restore_session`]'s `before_apply` hook,
//! strictly after `settle(load_blocker)` and right before the target state
//! applies.
//!
//! - Every `Load` captures the live settled state onto the undo stack. Undone
//!   states still on the redo stack move below it, the most recently played one
//!   on top, so `Undo` first returns to before the `Load` and then to them.
//! - `Undo` steps back through undo history one entry per press, moving the
//!   replaced live state onto the redo stack.
//! - `Redo` steps forward through redo history one entry per press, moving the
//!   replaced live state back onto the undo stack.
//! - Each stack keeps its newest [`UNDO_RING_CAPACITY`] / [`REDO_RING_CAPACITY`]
//!   entries. An older entry is deleted only when another intact entry holds the
//!   same in-game save (cartridge save and Controller Paks), so a stack grows
//!   past its capacity by at most one entry per distinct in-game save.
//! - A restored entry is never deleted from disk until BOTH `state.restore()`
//!   succeeds AND the replaced live state has been stored atomically on disk.
//! - A damaged newest entry is skipped (left intact on disk, never silently
//!   deleted) so older good entries remain reachable, and the caller is told
//!   how many damaged entries were skipped. No later step deletes, renames or
//!   overwrites a file that cannot be read.
//! - On restart ([`UndoRing::open`]), compatible `undo-*.fn64state` and
//!   `redo-*.fn64state` files survive under the same rule, verified by SHA-256
//!   so damaged files stay on disk without taking a slot or evicting an intact
//!   entry.

use super::meta::{
    decode_file_with_meta, encode_file_with_meta, now_unix_ms, verify_file_integrity_and_meta,
    SlotMeta, MASTER_CLOCK_HZ,
};
use super::{
    restore_session, write_atomically, LoadableState, SaveStateError, StateFileError,
    MAX_FILE_BYTES,
};
use fn64_runtime::multiplayer::CONTROLLER_PORT_COUNT;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Newest safety snapshots always kept in the undo stack. Older ones stay only
/// while no other entry holds their in-game save.
pub const UNDO_RING_CAPACITY: usize = 8;

/// Newest undone snapshots always kept in the redo stack, under the same rule.
pub const REDO_RING_CAPACITY: usize = 8;

/// Highest sequence number the app writes. A larger one in a file name is not
/// ours, and leaves no room to number the entries after it.
const MAX_SEQ: u64 = u64::MAX / 2;

/// Metadata for one safety snapshot stored in [`UndoRing`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoEntry {
    pub seq: u64,
    pub meta: SlotMeta,
}

/// Result of a completed [`UndoRing::undo_load`] or [`UndoRing::redo_load`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoOutcome {
    /// The replaced live state stored onto the opposite stack.
    pub stored: UndoEntry,
    /// Number of damaged newer entries skipped (and left on disk) before
    /// reaching the restored entry.
    pub skipped_damaged: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum UndoLoadError<E> {
    #[error("nothing to undo")]
    Empty,
    #[error("nothing to redo")]
    NothingToRedo,
    #[error("all {skipped} saved history snapshot(s) are damaged (left on disk): {reason}")]
    AllDamaged { skipped: usize, reason: String },
    #[error("safety capture failed: {0}")]
    SafetyCapture(SaveStateError),
    #[error("safety snapshot could not be stored: {0}")]
    SafetyStore(StateFileError),
    #[error(transparent)]
    Restore(SaveStateError),
    #[error(transparent)]
    BeforeApply(E),
    #[error(transparent)]
    File(StateFileError),
}

enum HookError<E> {
    Restore(SaveStateError),
    SafetyCapture(SaveStateError),
    SafetyStore(StateFileError),
    BeforeApply(E),
}

impl<E> From<SaveStateError> for HookError<E> {
    fn from(error: SaveStateError) -> Self {
        Self::Restore(error)
    }
}

impl<E> From<HookError<E>> for UndoLoadError<E> {
    fn from(error: HookError<E>) -> Self {
        match error {
            HookError::Restore(e) => Self::Restore(e),
            HookError::SafetyCapture(e) => Self::SafetyCapture(e),
            HookError::SafetyStore(e) => Self::SafetyStore(e),
            HookError::BeforeApply(e) => Self::BeforeApply(e),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StackKind {
    Undo,
    Redo,
}

impl StackKind {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Undo => "undo-",
            Self::Redo => "redo-",
        }
    }

    const fn capacity(self) -> usize {
        match self {
            Self::Undo => UNDO_RING_CAPACITY,
            Self::Redo => REDO_RING_CAPACITY,
        }
    }
}

/// What a history entry would bring back of the player's in-game saves.
/// Reading it inflates the whole session, so it happens only once a stack is
/// over capacity, and once per entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InGameSave {
    Unread,
    /// The file cannot be read back; nothing may treat it as redundant.
    Unknown,
    /// The state carries no cartridge save and no Controller Pak.
    Nothing,
    Digest([u8; 32]),
}

impl InGameSave {
    fn of(state: &LoadableState) -> Self {
        let images = std::iter::once(state.cartridge_save())
            .chain((0..CONTROLLER_PORT_COUNT).map(|port| state.controller_pak_image(port)));
        let mut hasher = Sha256::new();
        let mut any = false;
        for image in images {
            any |= image.is_some();
            hasher.update([u8::from(image.is_some())]);
            hasher.update((image.map_or(0, <[u8]>::len) as u64).to_le_bytes());
            hasher.update(image.unwrap_or_default());
        }
        if any { Self::Digest(hasher.finalize().into()) } else { Self::Nothing }
    }
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    entry: UndoEntry,
    in_game_save: InGameSave,
}

impl HistoryEntry {
    fn new(entry: UndoEntry) -> Self {
        Self { entry, in_game_save: InGameSave::Unread }
    }
}

/// An uncommitted history file written atomically before `state.restore()`. If
/// anything fails before commit, [`Self::cleanup`] removes it so neither stack
/// nor the directory leaks stray files.
struct StagedEntry {
    kind: StackKind,
    entry: UndoEntry,
    path: PathBuf,
    /// First of the free numbers reserved below `entry.seq`, one for each redo
    /// entry a `Load` moves under it.
    first_reserved_seq: u64,
}

impl StagedEntry {
    fn cleanup(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Undo + Redo history for one ROM, persisted atomically under
/// `<states>/<rom-digest>/undo/{undo,redo}-<seq>.fn64state`.
#[derive(Clone, Debug)]
pub struct UndoRing {
    directory: PathBuf,
    rom_sha256: [u8; 32],
    undo_entries: VecDeque<HistoryEntry>,
    redo_entries: VecDeque<HistoryEntry>,
    next_seq: u64,
}

impl UndoRing {
    /// Start an empty ring rooted at `directory`. Does not create the directory
    /// until an entry is written.
    pub fn new(directory: PathBuf, rom_sha256: [u8; 32]) -> Self {
        Self {
            directory,
            rom_sha256,
            undo_entries: VecDeque::new(),
            redo_entries: VecDeque::new(),
            next_seq: 1,
        }
    }

    /// Open an existing undo directory (if present), keeping every intact
    /// compatible entry except those past capacity whose in-game save another
    /// entry holds. Newer-version, older-version, damaged, or otherwise
    /// unreadable files are left untouched on disk, never count against a
    /// capacity, and are skipped by `next_seq`. So are files whose name the app
    /// does not write (leading zeros, numbers above [`MAX_SEQ`]).
    pub fn open(directory: PathBuf, rom_sha256: [u8; 32]) -> Self {
        let mut found_undo: Vec<UndoEntry> = Vec::new();
        let mut found_redo: Vec<UndoEntry> = Vec::new();
        let mut max_seen_seq = 0u64;
        if let Ok(read_dir) = std::fs::read_dir(&directory) {
            for item in read_dir.flatten() {
                let path = item.path();
                let (seq, found) = if let Some(seq) = parse_seq(&path, StackKind::Undo) {
                    (seq, &mut found_undo)
                } else if let Some(seq) = parse_seq(&path, StackKind::Redo) {
                    (seq, &mut found_redo)
                } else {
                    continue;
                };
                max_seen_seq = max_seen_seq.max(seq);
                if let Ok(meta) = verify_file_integrity_and_meta(rom_sha256, &path) {
                    found.push(UndoEntry { seq, meta });
                }
            }
        }
        found_undo.sort_by_key(|entry| entry.seq);
        found_redo.sort_by_key(|entry| entry.seq);
        let mut ring = Self {
            directory,
            rom_sha256,
            undo_entries: found_undo.into_iter().map(HistoryEntry::new).collect(),
            redo_entries: found_redo.into_iter().map(HistoryEntry::new).collect(),
            next_seq: max_seen_seq + 1,
        };
        ring.trim(StackKind::Undo);
        ring.trim(StackKind::Redo);
        ring
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn path_for(&self, seq: u64) -> PathBuf {
        self.path_for_kind(StackKind::Undo, seq)
    }

    pub fn redo_path_for(&self, seq: u64) -> PathBuf {
        self.path_for_kind(StackKind::Redo, seq)
    }

    fn path_for_kind(&self, kind: StackKind, seq: u64) -> PathBuf {
        self.directory.join(format!("{}{seq}.fn64state", kind.prefix()))
    }

    fn stack(&self, kind: StackKind) -> &VecDeque<HistoryEntry> {
        match kind {
            StackKind::Undo => &self.undo_entries,
            StackKind::Redo => &self.redo_entries,
        }
    }

    fn stack_mut(&mut self, kind: StackKind) -> &mut VecDeque<HistoryEntry> {
        match kind {
            StackKind::Undo => &mut self.undo_entries,
            StackKind::Redo => &mut self.redo_entries,
        }
    }

    pub fn len(&self) -> usize {
        self.undo_entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.undo_entries.is_empty()
    }

    pub fn redo_len(&self) -> usize {
        self.redo_entries.len()
    }

    pub fn has_redo(&self) -> bool {
        !self.redo_entries.is_empty()
    }

    pub fn newest(&self) -> Option<&UndoEntry> {
        self.undo_entries.back().map(|held| &held.entry)
    }

    pub fn oldest(&self) -> Option<&UndoEntry> {
        self.undo_entries.front().map(|held| &held.entry)
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &UndoEntry> {
        self.undo_entries.iter().map(|held| &held.entry)
    }

    pub fn redo_entries(&self) -> impl DoubleEndedIterator<Item = &UndoEntry> {
        self.redo_entries.iter().map(|held| &held.entry)
    }

    /// Push a safety snapshot directly onto the undo stack, as a `Load` does.
    pub fn push(&mut self, meta: SlotMeta, payload: &[u8]) -> Result<UndoEntry, StateFileError> {
        let staged = self.stage_write(StackKind::Undo, meta, payload)?;
        let entry = staged.entry.clone();
        self.commit_load(staged);
        Ok(entry)
    }

    /// Read and decode the newest *intact* entry in the undo stack, skipping
    /// any newer damaged entry without deleting it from disk.
    pub fn read_newest(&self) -> Result<(UndoEntry, Vec<u8>), StateFileError> {
        if self.undo_entries.is_empty() {
            return Err(StateFileError::Empty);
        }
        let mut last_err = StateFileError::Empty;
        for entry in self.entries().rev() {
            match self.read_seq(entry.seq) {
                Ok(payload) => return Ok((entry.clone(), payload)),
                Err(error) => last_err = error,
            }
        }
        Err(last_err)
    }

    /// Read the raw session payload for an undo entry sequence number.
    pub fn read_seq(&self, seq: u64) -> Result<Vec<u8>, StateFileError> {
        self.read_path(&self.path_for(seq))
    }

    /// Read the raw session payload for a redo entry sequence number.
    pub fn read_redo_seq(&self, seq: u64) -> Result<Vec<u8>, StateFileError> {
        self.read_path(&self.redo_path_for(seq))
    }

    fn read_path(&self, path: &Path) -> Result<Vec<u8>, StateFileError> {
        let file = std::fs::File::open(path).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => StateFileError::Empty,
            _ => error.into(),
        })?;
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(StateFileError::Damaged);
        }
        let (_, payload) = decode_file_with_meta(self.rom_sha256, &bytes)?;
        Ok(payload)
    }

    /// Load `target` after safety-capturing the current settled session onto
    /// the undo stack. On success, undone states still on the redo stack move
    /// onto the undo stack below it.
    pub fn load_with_undo<E>(
        &mut self,
        target: LoadableState,
        safety_meta: SlotMeta,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoEntry, UndoLoadError<E>> {
        self.load_with_capture(
            target,
            safety_meta,
            fn64_abi::save_state::capture,
            before_apply_backup,
        )
    }

    /// Same as [`Self::load_with_undo`] with an injectable safety-capture
    /// function for fault-injection tests.
    pub fn load_with_capture<E>(
        &mut self,
        target: LoadableState,
        safety_meta: SlotMeta,
        capture_safety: impl FnOnce() -> Result<Vec<u8>, SaveStateError>,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoEntry, UndoLoadError<E>> {
        let staged = self.run_restore_transaction(
            target,
            StackKind::Undo,
            safety_meta,
            capture_safety,
            before_apply_backup,
        )?;
        let entry = staged.entry.clone();
        self.commit_load(staged);
        Ok(entry)
    }

    /// Step back to the newest intact undo entry, moving the replaced live
    /// state onto the redo stack. Damaged newer entries are skipped (left
    /// untouched on disk) and counted in [`UndoOutcome::skipped_damaged`].
    pub fn undo_load<E>(
        &mut self,
        safety_meta: SlotMeta,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        self.undo_load_with_capture(
            safety_meta,
            fn64_abi::save_state::capture,
            before_apply_backup,
        )
    }

    /// Same as [`Self::undo_load`] with an injectable safety-capture function
    /// for fault-injection tests.
    pub fn undo_load_with_capture<E>(
        &mut self,
        safety_meta: SlotMeta,
        capture_safety: impl FnOnce() -> Result<Vec<u8>, SaveStateError>,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        self.step_history(
            StackKind::Undo,
            safety_meta,
            capture_safety,
            before_apply_backup,
        )
    }

    /// Step forward to the newest intact redo entry, moving the replaced live
    /// state back onto the undo stack.
    pub fn redo_load<E>(
        &mut self,
        safety_meta: SlotMeta,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        self.redo_load_with_capture(
            safety_meta,
            fn64_abi::save_state::capture,
            before_apply_backup,
        )
    }

    /// Same as [`Self::redo_load`] with an injectable safety-capture function
    /// for fault-injection tests.
    pub fn redo_load_with_capture<E>(
        &mut self,
        safety_meta: SlotMeta,
        capture_safety: impl FnOnce() -> Result<Vec<u8>, SaveStateError>,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        self.step_history(
            StackKind::Redo,
            safety_meta,
            capture_safety,
            before_apply_backup,
        )
    }

    /// Step along `source` (`Undo` -> store replaced on `Redo`, or `Redo` ->
    /// store replaced on `Undo`). Never deletes the restored entry until both
    /// `state.restore()` succeeded and the replaced live state is stored.
    fn step_history<E>(
        &mut self,
        source: StackKind,
        safety_meta: SlotMeta,
        capture_safety: impl FnOnce() -> Result<Vec<u8>, SaveStateError>,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        let dest = match source {
            StackKind::Undo => StackKind::Redo,
            StackKind::Redo => StackKind::Undo,
        };
        let stack_len = self.stack(source).len();
        if stack_len == 0 {
            return Err(match source {
                StackKind::Undo => UndoLoadError::Empty,
                StackKind::Redo => UndoLoadError::NothingToRedo,
            });
        }

        let mut skipped_damaged = 0usize;
        let mut last_reason = String::new();
        let mut chosen: Option<(usize, LoadableState)> = None;

        for idx in (0..stack_len).rev() {
            match self.read_state(source, self.stack(source)[idx].entry.seq) {
                Ok(state) => {
                    chosen = Some((idx, state));
                    break;
                }
                Err(error) => {
                    skipped_damaged += 1;
                    last_reason = error.to_string();
                }
            }
        }

        let Some((good_idx, target)) = chosen else {
            return Err(UndoLoadError::AllDamaged {
                skipped: skipped_damaged,
                reason: last_reason,
            });
        };

        // Run restore_session with safety capture staged to `dest`. The
        // restored `source` entry remains intact on disk throughout this call.
        let staged = self.run_restore_transaction(
            target,
            dest,
            safety_meta,
            capture_safety,
            before_apply_backup,
        )?;
        let stored = staged.entry.clone();

        // Commit only AFTER both restore succeeded and `staged` is on disk:
        // 1. Detach skipped damaged entries from memory ONLY (leave files on disk).
        // 2. Pop the restored good entry and delete its file now that the
        //    restored state is live and the replaced state is stored.
        let source_stack = self.stack_mut(source);
        source_stack.truncate(good_idx + 1);
        let restored = source_stack.pop_back().expect("good_idx was valid");
        let _ = std::fs::remove_file(self.path_for_kind(source, restored.entry.seq));

        // 3. Push the replaced live state onto `dest`.
        self.next_seq = staged.entry.seq + 1;
        self.stack_mut(dest).push_back(HistoryEntry::new(staged.entry));
        self.trim(dest);

        Ok(UndoOutcome { stored, skipped_damaged })
    }

    fn run_restore_transaction<E>(
        &self,
        target: LoadableState,
        dest: StackKind,
        mut safety_meta: SlotMeta,
        capture_safety: impl FnOnce() -> Result<Vec<u8>, SaveStateError>,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<StagedEntry, UndoLoadError<E>> {
        let mut staged: Option<StagedEntry> = None;
        let result = restore_session(target, |state| {
            let captured = capture_safety().map_err(HookError::SafetyCapture)?;
            if safety_meta.saved_at_unix_ms.is_none() {
                safety_meta.saved_at_unix_ms = now_unix_ms();
            }
            if safety_meta.play_time_secs.is_none() {
                safety_meta.play_time_secs = Some(fn64_abi::sim_time() / MASTER_CLOCK_HZ);
            }
            let written = self
                .stage_write(dest, safety_meta, &captured)
                .map_err(HookError::SafetyStore)?;
            if let Err(error) = before_apply_backup(state) {
                written.cleanup();
                return Err(HookError::BeforeApply(error));
            }
            staged = Some(written);
            Ok(())
        });

        match result {
            Ok(()) => Ok(staged.expect("before_apply ran before Ok")),
            Err(error) => {
                if let Some(staged) = staged {
                    staged.cleanup();
                }
                Err(error.into())
            }
        }
    }

    fn stage_write(
        &self,
        kind: StackKind,
        meta: SlotMeta,
        payload: &[u8],
    ) -> Result<StagedEntry, StateFileError> {
        let moved_below = match kind {
            StackKind::Undo => self.redo_entries.len() as u64,
            StackKind::Redo => 0,
        };
        let first_reserved_seq = self.free_seqs(moved_below + 1)?;
        let seq = first_reserved_seq + moved_below;
        let path = self.path_for_kind(kind, seq);
        let bytes = encode_file_with_meta(self.rom_sha256, &meta, payload);
        write_atomically(&path, &bytes)?;
        Ok(StagedEntry { kind, entry: UndoEntry { seq, meta }, path, first_reserved_seq })
    }

    /// First of `count` consecutive numbers at or above `next_seq` that no undo
    /// or redo file uses, so a write or rename never lands on an existing file.
    fn free_seqs(&self, count: u64) -> Result<u64, StateFileError> {
        let taken = |seq: u64| {
            [StackKind::Undo, StackKind::Redo]
                .into_iter()
                .any(|kind| self.path_for_kind(kind, seq).symlink_metadata().is_ok())
        };
        let mut first = self.next_seq;
        while let Some(last) = first.checked_add(count - 1).filter(|last| *last <= MAX_SEQ) {
            match (first..=last).rev().find(|seq| taken(*seq)) {
                Some(used) => first = used + 1,
                None => return Ok(first),
            }
        }
        Err(io::Error::other("no undo history number is left").into())
    }

    fn commit_load(&mut self, staged: StagedEntry) {
        debug_assert_eq!(staged.kind, StackKind::Undo);
        // Redo entries hold play the player undid, possibly the newest in-game
        // save. Popping from the top puts the state played last just below the
        // new entry. A process stop between renames leaves every file in place
        // under one of its two names.
        let mut seq = staged.first_reserved_seq;
        let mut not_moved = VecDeque::new();
        while let Some(mut undone) = self.redo_entries.pop_back() {
            let from = self.redo_path_for(undone.entry.seq);
            if verify_file_integrity_and_meta(self.rom_sha256, &from).is_err() {
                continue;
            }
            if std::fs::rename(&from, self.path_for(seq)).is_err() {
                not_moved.push_front(undone);
                continue;
            }
            undone.entry.seq = seq;
            self.undo_entries.push_back(undone);
            seq += 1;
        }
        self.redo_entries = not_moved;
        self.next_seq = staged.entry.seq + 1;
        self.undo_entries.push_back(HistoryEntry::new(staged.entry));
        self.trim(StackKind::Undo);
    }

    fn read_state(&self, kind: StackKind, seq: u64) -> Result<LoadableState, StateFileError> {
        let payload = self.read_path(&self.path_for_kind(kind, seq))?;
        LoadableState::decode(&payload).map_err(|_| StateFileError::Damaged)
    }

    /// Delete entries past `kind`'s capacity, oldest first, except those whose
    /// in-game save no other intact entry holds.
    fn trim(&mut self, kind: StackKind) {
        let mut idx = 0;
        while self.stack(kind).len() - idx > kind.capacity() {
            if !self.is_redundant(kind, idx) {
                idx += 1;
                continue;
            }
            if let Some(redundant) = self.stack_mut(kind).remove(idx) {
                let _ = std::fs::remove_file(self.path_for_kind(kind, redundant.entry.seq));
            }
        }
    }

    fn is_redundant(&mut self, kind: StackKind, idx: usize) -> bool {
        let save = self.in_game_save(kind, idx);
        if matches!(save, InGameSave::Unread | InGameSave::Unknown) || !self.is_intact(kind, idx) {
            return false;
        }
        if save == InGameSave::Nothing {
            return true;
        }
        for other_kind in [StackKind::Undo, StackKind::Redo] {
            for other in (0..self.stack(other_kind).len()).rev() {
                if (other_kind, other) != (kind, idx)
                    && self.in_game_save(other_kind, other) == save
                    && self.is_intact(other_kind, other)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Whether the file is still readable now, whatever was cached earlier.
    fn is_intact(&self, kind: StackKind, idx: usize) -> bool {
        let path = self.path_for_kind(kind, self.stack(kind)[idx].entry.seq);
        verify_file_integrity_and_meta(self.rom_sha256, &path).is_ok()
    }

    fn in_game_save(&mut self, kind: StackKind, idx: usize) -> InGameSave {
        let held = &self.stack(kind)[idx];
        if held.in_game_save != InGameSave::Unread {
            return held.in_game_save;
        }
        let save = self
            .read_state(kind, held.entry.seq)
            .map_or(InGameSave::Unknown, |state| InGameSave::of(&state));
        self.stack_mut(kind)[idx].in_game_save = save;
        save
    }
}

/// The sequence number in a name exactly as [`UndoRing::path_for_kind`] writes
/// it. Any other spelling would name a different file when read back.
fn parse_seq(path: &Path, kind: StackKind) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let digits = name.strip_prefix(kind.prefix())?.strip_suffix(".fn64state")?;
    let seq = digits.parse::<u64>().ok()?;
    (seq <= MAX_SEQ && seq.to_string() == digits).then_some(seq)
}
