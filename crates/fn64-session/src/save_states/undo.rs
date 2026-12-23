//! Bounded on-disk Undo / Redo Load history (capacity 8 each, oldest evicted).
//!
//! Safety capture runs inside [`super::restore_session`]'s `before_apply` hook,
//! strictly after `settle(load_blocker)` and right before the target state
//! applies.
//!
//! - Every `Load` captures the live settled state onto the undo stack (evicting
//!   the oldest past [`UNDO_RING_CAPACITY`]) and starts a new branch by
//!   clearing redo entries while preserving older undo history.
//! - `Undo` steps back through undo history one entry per press, moving the
//!   replaced live state onto the redo stack (bounded to [`REDO_RING_CAPACITY`]).
//! - `Redo` steps forward through redo history one entry per press, moving the
//!   replaced live state back onto the undo stack.
//! - A restored entry is never deleted from disk until BOTH `state.restore()`
//!   succeeds AND the replaced live state has been stored atomically on disk.
//! - A damaged newest entry is skipped (left intact on disk, never silently
//!   deleted) so older good entries remain reachable, and the caller is told
//!   how many damaged entries were skipped.
//! - On restart ([`UndoRing::open`]), both compatible `undo-*.fn64state` and
//!   `redo-*.fn64state` files survive (up to 8 each, verified by SHA-256 without
//!   inflating RDRAM so damaged files stay on disk without taking a slot or
//!   evicting an intact entry).

use super::meta::{
    decode_file_with_meta, encode_file_with_meta, now_unix_ms, verify_file_integrity_and_meta,
    SlotMeta, MASTER_CLOCK_HZ,
};
use super::{
    restore_session, write_atomically, LoadableState, SaveStateError, StateFileError,
    MAX_FILE_BYTES,
};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Maximum safety snapshots kept in the undo stack; pushing a ninth evicts the
/// oldest entry from memory and disk.
pub const UNDO_RING_CAPACITY: usize = 8;

/// Maximum undone snapshots kept in the redo stack; pushing a ninth evicts the
/// oldest redo entry from memory and disk.
pub const REDO_RING_CAPACITY: usize = 8;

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

/// An uncommitted history file written atomically before `state.restore()`. If
/// anything fails before commit, [`Self::cleanup`] removes it so neither stack
/// nor the directory leaks stray files.
struct StagedEntry {
    kind: StackKind,
    entry: UndoEntry,
    path: PathBuf,
}

impl StagedEntry {
    fn cleanup(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Bounded Undo + Redo history for one ROM, persisted atomically under
/// `<states>/<rom-digest>/undo/{undo,redo}-<seq>.fn64state`.
#[derive(Clone, Debug)]
pub struct UndoRing {
    directory: PathBuf,
    rom_sha256: [u8; 32],
    undo_entries: VecDeque<UndoEntry>,
    redo_entries: VecDeque<UndoEntry>,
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

    /// Open an existing undo directory (if present), keeping the newest
    /// [`UNDO_RING_CAPACITY`] intact compatible undo entries and the newest
    /// [`REDO_RING_CAPACITY`] intact compatible redo entries (oldest excess
    /// evicted). Newer-version, older-version, damaged, or otherwise
    /// unreadable files are left untouched on disk, excluded from the 8-slot
    /// caps so they never evict intact entries, and skipped by `next_seq`.
    pub fn open(directory: PathBuf, rom_sha256: [u8; 32]) -> Self {
        let mut found_undo: Vec<(u64, PathBuf, SlotMeta)> = Vec::new();
        let mut found_redo: Vec<(u64, PathBuf, SlotMeta)> = Vec::new();
        let mut max_seen_seq = 0u64;
        if let Ok(read_dir) = std::fs::read_dir(&directory) {
            for item in read_dir.flatten() {
                let path = item.path();
                if let Some(seq) = parse_seq(&path, "redo-") {
                    max_seen_seq = max_seen_seq.max(seq);
                    if let Ok(meta) = verify_file_integrity_and_meta(rom_sha256, &path) {
                        found_redo.push((seq, path, meta));
                    }
                    continue;
                }
                let Some(seq) = parse_seq(&path, "undo-") else {
                    continue;
                };
                max_seen_seq = max_seen_seq.max(seq);
                if let Ok(meta) = verify_file_integrity_and_meta(rom_sha256, &path) {
                    found_undo.push((seq, path, meta));
                }
            }
        }
        found_undo.sort_by_key(|(seq, _, _)| *seq);
        while found_undo.len() > UNDO_RING_CAPACITY {
            let (_, oldest, _) = found_undo.remove(0);
            let _ = std::fs::remove_file(oldest);
        }
        found_redo.sort_by_key(|(seq, _, _)| *seq);
        while found_redo.len() > REDO_RING_CAPACITY {
            let (_, oldest, _) = found_redo.remove(0);
            let _ = std::fs::remove_file(oldest);
        }
        let undo_entries = found_undo
            .into_iter()
            .map(|(seq, _, meta)| UndoEntry { seq, meta })
            .collect();
        let redo_entries = found_redo
            .into_iter()
            .map(|(seq, _, meta)| UndoEntry { seq, meta })
            .collect();
        Self {
            directory,
            rom_sha256,
            undo_entries,
            redo_entries,
            next_seq: max_seen_seq.saturating_add(1).max(1),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn path_for(&self, seq: u64) -> PathBuf {
        self.directory.join(format!("undo-{seq}.fn64state"))
    }

    pub fn redo_path_for(&self, seq: u64) -> PathBuf {
        self.directory.join(format!("redo-{seq}.fn64state"))
    }

    fn path_for_kind(&self, kind: StackKind, seq: u64) -> PathBuf {
        match kind {
            StackKind::Undo => self.path_for(seq),
            StackKind::Redo => self.redo_path_for(seq),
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
        self.undo_entries.back()
    }

    pub fn oldest(&self) -> Option<&UndoEntry> {
        self.undo_entries.front()
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &UndoEntry> {
        self.undo_entries.iter()
    }

    pub fn redo_entries(&self) -> impl DoubleEndedIterator<Item = &UndoEntry> {
        self.redo_entries.iter()
    }

    /// Push a safety snapshot directly onto the undo stack, evicting the
    /// oldest entry past [`UNDO_RING_CAPACITY`] and clearing redo entries.
    pub fn push(&mut self, meta: SlotMeta, payload: &[u8]) -> Result<UndoEntry, StateFileError> {
        let staged = self.stage_write(StackKind::Undo, meta, payload)?;
        self.commit_load(staged);
        Ok(self.undo_entries.back().expect("just pushed").clone())
    }

    /// Read and decode the newest *intact* entry in the undo stack, skipping
    /// any newer damaged entry without deleting it from disk.
    pub fn read_newest(&self) -> Result<(UndoEntry, Vec<u8>), StateFileError> {
        if self.undo_entries.is_empty() {
            return Err(StateFileError::Empty);
        }
        let mut last_err = StateFileError::Empty;
        for entry in self.undo_entries.iter().rev() {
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
    /// the undo stack. On success, drops any pending redo branch while keeping
    /// older undo history.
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
        let stack_len = match source {
            StackKind::Undo => self.undo_entries.len(),
            StackKind::Redo => self.redo_entries.len(),
        };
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
            let seq = match source {
                StackKind::Undo => self.undo_entries[idx].seq,
                StackKind::Redo => self.redo_entries[idx].seq,
            };
            let path = self.path_for_kind(source, seq);
            match self.read_path(&path).and_then(|bytes| {
                LoadableState::decode(&bytes).map_err(|_| StateFileError::Damaged)
            }) {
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
        let (source_stack, dest_stack, dest_cap) = match source {
            StackKind::Undo => (&mut self.undo_entries, &mut self.redo_entries, REDO_RING_CAPACITY),
            StackKind::Redo => (&mut self.redo_entries, &mut self.undo_entries, UNDO_RING_CAPACITY),
        };
        for _ in 0..skipped_damaged {
            source_stack.pop_back();
        }
        debug_assert_eq!(source_stack.len(), good_idx + 1);
        let restored = source_stack.pop_back().expect("good_idx was valid");
        let restored_path = match source {
            StackKind::Undo => self.directory.join(format!("undo-{}.fn64state", restored.seq)),
            StackKind::Redo => self.directory.join(format!("redo-{}.fn64state", restored.seq)),
        };
        let _ = std::fs::remove_file(restored_path);

        // 3. Push the replaced live state onto `dest`, evicting oldest past cap.
        self.next_seq = self.next_seq.max(staged.entry.seq.saturating_add(1));
        dest_stack.push_back(staged.entry);
        while dest_stack.len() > dest_cap {
            if let Some(oldest) = dest_stack.pop_front() {
                let oldest_path = match dest {
                    StackKind::Undo => self.directory.join(format!("undo-{}.fn64state", oldest.seq)),
                    StackKind::Redo => self.directory.join(format!("redo-{}.fn64state", oldest.seq)),
                };
                let _ = std::fs::remove_file(oldest_path);
            }
        }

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
        let seq = self.next_seq;
        let path = self.path_for_kind(kind, seq);
        let bytes = encode_file_with_meta(self.rom_sha256, &meta, payload);
        write_atomically(&path, &bytes)?;
        Ok(StagedEntry { kind, entry: UndoEntry { seq, meta }, path })
    }

    fn commit_load(&mut self, staged: StagedEntry) {
        debug_assert_eq!(staged.kind, StackKind::Undo);
        self.next_seq = self.next_seq.max(staged.entry.seq.saturating_add(1));
        self.undo_entries.push_back(staged.entry);
        while self.undo_entries.len() > UNDO_RING_CAPACITY {
            if let Some(oldest) = self.undo_entries.pop_front() {
                let _ = std::fs::remove_file(self.path_for(oldest.seq));
            }
        }
        // A new load after Undo starts a new branch: drop only redo entries,
        // keeping older undo history intact.
        while let Some(redo) = self.redo_entries.pop_front() {
            let _ = std::fs::remove_file(self.redo_path_for(redo.seq));
        }
    }
}

fn parse_seq(path: &Path, prefix: &str) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let middle = name.strip_prefix(prefix)?.strip_suffix(".fn64state")?;
    middle.parse::<u64>().ok()
}
