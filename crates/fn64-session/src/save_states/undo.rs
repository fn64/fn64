//! Bounded on-disk Undo Load ring (capacity 8, oldest evicted).
//!
//! Safety capture runs inside [`super::restore_session`]'s `before_apply` hook,
//! strictly after `settle(load_blocker)` and right before the loaded state
//! applies. If capturing or writing the safety copy fails, the load aborts
//! before the backup hook or `LoadableState::restore` touches the live session
//! or player save files.

use super::meta::{
    decode_file_with_meta, encode_file_with_meta, now_unix_ms, read_file_meta, SlotMeta,
    MASTER_CLOCK_HZ,
};
use super::{
    restore_session, write_atomically, LoadableState, SaveStateError, StateFileError,
    MAX_FILE_BYTES,
};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Maximum safety snapshots kept in the undo ring; pushing a ninth evicts the
/// oldest entry from memory and disk.
pub const UNDO_RING_CAPACITY: usize = 8;

/// Metadata for one safety snapshot stored in [`UndoRing`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoEntry {
    pub seq: u64,
    pub meta: SlotMeta,
}

#[derive(Debug, thiserror::Error)]
pub enum UndoLoadError<E> {
    #[error("nothing to undo")]
    Empty,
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

/// An uncommitted undo file written atomically before `state.restore()`. If
/// anything fails before commit, [`Self::cleanup`] removes it so the ring and
/// directory stay untouched.
struct StagedEntry {
    entry: UndoEntry,
    path: PathBuf,
}

impl StagedEntry {
    fn cleanup(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Ring buffer of up to [`UNDO_RING_CAPACITY`] safety snapshots for one ROM,
/// persisted atomically under `<states>/<rom-digest>/undo/undo-<seq>.fn64state`.
#[derive(Clone, Debug)]
pub struct UndoRing {
    directory: PathBuf,
    rom_sha256: [u8; 32],
    entries: VecDeque<UndoEntry>,
    next_seq: u64,
}

impl UndoRing {
    /// Start an empty ring rooted at `directory`. Does not create the directory
    /// until an entry is written.
    pub fn new(directory: PathBuf, rom_sha256: [u8; 32]) -> Self {
        Self { directory, rom_sha256, entries: VecDeque::new(), next_seq: 1 }
    }

    /// Open an existing undo directory (if present), keeping the newest
    /// [`UNDO_RING_CAPACITY`] valid entries and pruning older ones.
    pub fn open(directory: PathBuf, rom_sha256: [u8; 32]) -> Self {
        let mut found: Vec<(u64, PathBuf, SlotMeta)> = Vec::new();
        if let Ok(read_dir) = std::fs::read_dir(&directory) {
            for item in read_dir.flatten() {
                let path = item.path();
                let Some(seq) = parse_undo_seq(&path) else {
                    continue;
                };
                if let Ok(meta) = read_file_meta(rom_sha256, &path) {
                    found.push((seq, path, meta));
                }
            }
        }
        found.sort_by_key(|(seq, _, _)| *seq);
        let next_seq = found.last().map_or(1, |(seq, _, _)| seq.saturating_add(1));
        while found.len() > UNDO_RING_CAPACITY {
            let (_, oldest, _) = found.remove(0);
            let _ = std::fs::remove_file(oldest);
        }
        let entries = found.into_iter().map(|(seq, _, meta)| UndoEntry { seq, meta }).collect();
        Self { directory, rom_sha256, entries, next_seq }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn path_for(&self, seq: u64) -> PathBuf {
        self.directory.join(format!("undo-{seq}.fn64state"))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn newest(&self) -> Option<&UndoEntry> {
        self.entries.back()
    }

    pub fn oldest(&self) -> Option<&UndoEntry> {
        self.entries.front()
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &UndoEntry> {
        self.entries.iter()
    }

    /// Push a safety snapshot directly, evicting the oldest entry if the ring
    /// already holds [`UNDO_RING_CAPACITY`] items.
    pub fn push(&mut self, meta: SlotMeta, payload: &[u8]) -> Result<UndoEntry, StateFileError> {
        let staged = self.stage_write(meta, payload)?;
        Ok(self.commit_staged(staged, false))
    }

    /// Read and decode the newest entry in the ring.
    pub fn read_newest(&self) -> Result<(UndoEntry, Vec<u8>), StateFileError> {
        let entry = self.entries.back().ok_or(StateFileError::Empty)?;
        let payload = self.read_seq(entry.seq)?;
        Ok((entry.clone(), payload))
    }

    /// Read the raw session payload for a specific entry sequence number.
    pub fn read_seq(&self, seq: u64) -> Result<Vec<u8>, StateFileError> {
        let file = std::fs::File::open(self.path_for(seq)).map_err(|error| match error.kind() {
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

    /// Load `target` after safety-capturing the current settled session into
    /// the undo ring. Runs inside [`restore_session`]'s `before_apply` hook so
    /// the safety capture and the caller's save-file backup see the exact same
    /// settled post-EEPROM state.
    pub fn load_with_undo<E>(
        &mut self,
        target: LoadableState,
        safety_meta: SlotMeta,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoEntry, UndoLoadError<E>> {
        self.restore_with_safety(
            target,
            safety_meta,
            fn64_abi::save_state::capture,
            before_apply_backup,
            false,
        )
    }

    /// Restore the newest undo entry and push the replaced state back onto the
    /// ring so Undo is itself undoable.
    pub fn undo_load<E>(
        &mut self,
        safety_meta: SlotMeta,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoEntry, UndoLoadError<E>> {
        self.undo_load_with_capture(safety_meta, fn64_abi::save_state::capture, before_apply_backup)
    }

    /// Same as [`Self::undo_load`] with an injectable safety-capture function
    /// for fault-injection tests.
    pub fn undo_load_with_capture<E>(
        &mut self,
        safety_meta: SlotMeta,
        capture_safety: impl FnOnce() -> Result<Vec<u8>, SaveStateError>,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoEntry, UndoLoadError<E>> {
        let (_, payload) = self.read_newest().map_err(|error| match error {
            StateFileError::Empty => UndoLoadError::Empty,
            other => UndoLoadError::File(other),
        })?;
        let target = LoadableState::decode(&payload).map_err(UndoLoadError::Restore)?;
        self.restore_with_safety(target, safety_meta, capture_safety, before_apply_backup, true)
    }

    /// Core load/undo transaction. Injectable `capture_safety` lets tests fault
    /// safety capture deterministically while running the real settle + backup
    /// + restore sequence.
    pub fn restore_with_safety<E>(
        &mut self,
        target: LoadableState,
        mut safety_meta: SlotMeta,
        capture_safety: impl FnOnce() -> Result<Vec<u8>, SaveStateError>,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
        replace_newest: bool,
    ) -> Result<UndoEntry, UndoLoadError<E>> {
        let mut staged: Option<StagedEntry> = None;
        let result = restore_session(target, |state| {
            let captured = capture_safety().map_err(HookError::SafetyCapture)?;
            if safety_meta.saved_at_unix_ms.is_none() {
                safety_meta.saved_at_unix_ms = now_unix_ms();
            }
            if safety_meta.play_time_secs.is_none() {
                safety_meta.play_time_secs = Some(fn64_abi::sim_time() / MASTER_CLOCK_HZ);
            }
            let written =
                self.stage_write(safety_meta, &captured).map_err(HookError::SafetyStore)?;
            if let Err(error) = before_apply_backup(state) {
                written.cleanup();
                return Err(HookError::BeforeApply(error));
            }
            staged = Some(written);
            Ok(())
        });

        match result {
            Ok(()) => {
                let staged = staged.expect("before_apply ran before Ok");
                Ok(self.commit_staged(staged, replace_newest))
            }
            Err(error) => {
                if let Some(staged) = staged {
                    staged.cleanup();
                }
                Err(error.into())
            }
        }
    }

    fn stage_write(&self, meta: SlotMeta, payload: &[u8]) -> Result<StagedEntry, StateFileError> {
        let seq = self.next_seq;
        let path = self.path_for(seq);
        let bytes = encode_file_with_meta(self.rom_sha256, &meta, payload);
        write_atomically(&path, &bytes)?;
        Ok(StagedEntry { entry: UndoEntry { seq, meta }, path })
    }

    fn commit_staged(&mut self, staged: StagedEntry, replace_newest: bool) -> UndoEntry {
        if replace_newest {
            if let Some(restored) = self.entries.pop_back() {
                let _ = std::fs::remove_file(self.path_for(restored.seq));
            }
        }
        let entry = staged.entry;
        self.next_seq = self.next_seq.max(entry.seq.saturating_add(1));
        self.entries.push_back(entry.clone());
        while self.entries.len() > UNDO_RING_CAPACITY {
            if let Some(oldest) = self.entries.pop_front() {
                let _ = std::fs::remove_file(self.path_for(oldest.seq));
            }
        }
        entry
    }
}

fn parse_undo_seq(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let middle = name.strip_prefix("undo-")?.strip_suffix(".fn64state")?;
    middle.parse::<u64>().ok()
}
