//! On-disk Undo / Redo Load history that never drops an in-game save.
//!
//! **Entry.** A file is a history entry only if it is a regular file (no link),
//! has a name this module writes, and decodes as a session of this ROM. That
//! one definition ([`UndoRing::usable_now`]) decides what counts toward the
//! newest [`UNDO_RING_CAPACITY`], what proves a duplicate, what a `Load` moves
//! and what numbers follow. Every other file stays untouched under its name.
//! [`UndoRing::open`] proves the newest entry of each stack, and only checks the
//! SHA-256 of the others, whose sessions are inflated when first needed.
//!
//! **Steps.** Safety capture runs inside [`super::restore_session`]'s
//! `before_apply` hook, strictly after `settle(load_blocker)` and right before
//! the target state applies. A target this session can never take is refused
//! first: the guest has not run, no hook was called and no file has moved.
//!
//! - `Load` captures the live state onto the undo stack. Undone states still on
//!   the redo stack move below it, the most recently played one on top, so
//!   `Undo` first returns to before the `Load` and then to them.
//! - `Undo` and `Redo` step one entry per press and move the replaced live state
//!   to the other stack. They pass over an entry that cannot be read, or that
//!   this session cannot take (another fn64 version, save chip or renderer), to
//!   the next good one. A passed-over entry leaves the stack for this run only.
//!
//! **Removal.** Only two steps delete a history file:
//!
//! - `Undo` / `Redo` delete the restored entry once [`SaveFiles::persist`]
//!   confirms the cartridge save and every Controller Pak it restored are in the
//!   player's save files. Otherwise the file stays and the outcome says why.
//! - A stack past its newest usable 8 drops an older entry when another entry
//!   holds the same [`InGameSaves`]. Both files are hashed again right before.
//!   The other entry must have been stored by this run: one from an earlier run
//!   may come from a setup this session cannot restore.
//!
//! No step replaces a file. New names are published with [`files::write_new`]
//! and [`files::link_new`], which fail if the name is taken.
//!
//! **Other writers.** The owner holds a [`super::StatesLock`], so no other fn64
//! writes here. Against any other program every removal first hashes both the
//! file and what makes it unnecessary ([`UndoRing::retire`]), and keeps the file
//! when either changed. What is left is the instant between that check and the
//! removal of the name.

use super::meta::{
    decode_file_with_meta, encode_file_with_meta, now_unix_ms, state_checksum,
    SlotMeta,
    MASTER_CLOCK_HZ,
};
use super::profile::SaveStatePolicy;
use super::{
    files, prepare_extension_restore_from_meta, restore_session_with_extension,
    settle_for_with_extension, ExtensionCheckpoint, LoadableState, PreparedExtensionRestore,
    SaveStateError, StateFileError, MAX_FILE_BYTES,
};
use fn64_runtime::multiplayer::CONTROLLER_PORT_COUNT;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

type SafetyCapture = fn() -> Result<(Vec<u8>, Option<ExtensionCheckpoint>), SaveStateError>;

/// Newest usable safety snapshots always kept in the undo stack. Older ones are
/// dropped only when another entry holds the same in-game saves.
pub const UNDO_RING_CAPACITY: usize = 8;

/// Newest undone snapshots always kept in the redo stack, under the same rule.
pub const REDO_RING_CAPACITY: usize = 8;

/// Highest sequence number the app writes. A larger one in a file name is not
/// ours, and leaves no room to number the entries after it.
const MAX_SEQ: u64 = u64::MAX / 2;

/// Numbers kept free for later entries. A file placed above this mark makes the
/// ring renumber its entries from the bottom.
const RENUMBER_ABOVE: u64 = MAX_SEQ - (1 << 32);

/// Entries from earlier runs that one step may inflate to look for duplicates,
/// which spreads the cost of a long history over many loads.
const OLD_ENTRIES_READ_PER_STEP: usize = 2;

/// The player's in-game saves inside a state: what restoring it puts in place
/// of the current ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InGameSaves {
    pub cartridge: Option<Vec<u8>>,
    pub controller_paks: [Option<Vec<u8>>; CONTROLLER_PORT_COUNT],
}

impl InGameSaves {
    pub fn of(state: &LoadableState) -> Self {
        Self {
            cartridge: state.cartridge_save().map(<[u8]>::to_vec),
            controller_paks: std::array::from_fn(|port| {
                state.controller_pak_image(port).map(<[u8]>::to_vec)
            }),
        }
    }

    /// Recover battery images without applying the machine state. Require a
    /// fresh directory so a partial recovery can never replace a live save.
    pub fn salvage(state: &LoadableState, directory: &Path) -> io::Result<Vec<PathBuf>> {
        let saves = Self::of(state);
        std::fs::create_dir(directory)?;
        let mut paths = Vec::new();
        let mut save = |name: &str, bytes: &[u8]| -> io::Result<()> {
            let path = directory.join(name);
            files::write_new(&path, bytes)?;
            if std::fs::read(&path)? != bytes {
                return Err(io::Error::other("recovered save failed verification"));
            }
            paths.push(path);
            Ok(())
        };
        if let Some(bytes) = saves.cartridge {
            save("cartridge.sav", &bytes)?;
        }
        for (port, image) in saves.controller_paks.into_iter().enumerate() {
            if let Some(bytes) = image {
                save(&format!("p{}.mpk", port + 1), &bytes)?;
            }
        }
        Ok(paths)
    }

    fn digest(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        for image in std::iter::once(&self.cartridge).chain(&self.controller_paks) {
            hasher.update([u8::from(image.is_some())]);
            let image = image.as_deref().unwrap_or_default();
            hasher.update((image.len() as u64).to_le_bytes());
            hasher.update(image);
        }
        hasher.finalize().into()
    }
}

/// The player's save files, as an `Undo` or `Redo` needs them.
///
/// A plain closure backs up only. It has nowhere to put a Controller Pak, so a
/// restored entry that holds one is kept.
pub trait SaveFiles {
    type Error;

    /// Refuse a step whose saves these files cannot take. Called before the
    /// step runs the guest, so nothing has changed yet.
    fn check(&mut self, _next: &LoadableState) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Back up what `next` is about to replace. An error cancels the step, and
    /// so can a later one: until [`Self::persist`], the backups that were there
    /// before must be able to come back.
    fn back_up(&mut self, next: &LoadableState) -> Result<(), Self::Error>;

    /// Put every save in `restored`, which the session now holds, durably on
    /// disk. The history file it came from is deleted only after `Ok`.
    fn persist(&mut self, restored: &InGameSaves) -> io::Result<()> {
        fn64_abi::flush_save()?;
        if restored.controller_paks.iter().any(Option::is_some) {
            return Err(io::Error::other("its Controller Pak has no save file"));
        }
        Ok(())
    }
}

impl<F, E> SaveFiles for F
where
    F: FnMut(&LoadableState) -> Result<(), E>,
{
    type Error = E;

    fn back_up(&mut self, next: &LoadableState) -> Result<(), E> {
        self(next)
    }
}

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
    /// Number of readable newer entries skipped (and left on disk) because this
    /// session cannot take them.
    pub skipped_unrestorable: usize,
    /// Why the restored in-game saves are not all in the player's save files.
    /// The restored entry's file is then still on disk.
    pub not_persisted: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum UndoLoadError<E> {
    #[error("nothing to undo")]
    Empty,
    #[error("nothing to redo")]
    NothingToRedo,
    #[error("all {skipped} saved history snapshot(s) are damaged (left on disk): {reason}")]
    AllDamaged { skipped: usize, reason: String },
    #[error(
        "none of {} saved history snapshot(s) can be loaded here (left on disk): {reason}",
        damaged + unrestorable
    )]
    NoneRestorable {
        damaged: usize,
        unrestorable: usize,
        reason: String,
    },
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

/// What reading an entry's session found, valid for exactly those bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Contents {
    state_checksum: [u8; 32],
    in_game_saves: [u8; 32],
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    entry: UndoEntry,
    contents: Option<Contents>,
    /// State SHA-256 of an entry this run captured, which this session can
    /// therefore restore. `None` for an entry from an earlier run.
    stored_by_this_run: Option<[u8; 32]>,
}

/// A history file and the session bytes it was seen to hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SeenFile {
    kind: StackKind,
    seq: u64,
    state_checksum: [u8; 32],
}

/// An uncommitted history file, published before `state.restore()`. If anything
/// fails before commit, [`UndoRing::withdraw`] removes it so neither stack nor
/// the directory leaks stray files.
struct StagedEntry {
    entry: UndoEntry,
    file: SeenFile,
    /// First of the free numbers reserved below `entry.seq`, one for each redo
    /// entry a `Load` moves under it.
    first_reserved_seq: u64,
}

/// Undo + Redo history for one ROM, persisted atomically under
/// `<states>/<rom-digest>/undo/{undo,redo}-<seq>.fn64save`.
#[derive(Clone, Debug)]
pub struct UndoRing {
    archive: super::Archive,
    directory: PathBuf,
    rom_sha256: [u8; 32],
    policy: SaveStatePolicy,
    confined_dir: Option<Arc<files::PinnedStateDir>>,
    undo_entries: VecDeque<HistoryEntry>,
    redo_entries: VecDeque<HistoryEntry>,
    next_seq: u64,
    other_versions: usize,
}

impl UndoRing {
    /// Start an empty ring rooted at `directory`. Does not create the directory
    /// until an entry is written.
    pub fn new(directory: PathBuf, rom_sha256: [u8; 32]) -> Self {
        Self::new_with_policy(directory, rom_sha256, SaveStatePolicy::default())
    }

    pub fn new_with_policy(
        directory: PathBuf,
        rom_sha256: [u8; 32],
        policy: SaveStatePolicy,
    ) -> Self {
        Self {
            directory,
            rom_sha256,
            policy,
            archive: None,
            confined_dir: None,
            undo_entries: VecDeque::new(),
            redo_entries: VecDeque::new(),
            next_seq: 1,
            other_versions: 0,
        }
    }

    pub(super) fn open_for_slots(slots: &super::StateSlots) -> Self {
        let mut ring =
            Self::new_with_policy(slots.undo_dir(), slots.rom_sha256, slots.policy.clone());
        ring.confined_dir = slots.confined_undo_dir.clone();
        ring.archive = slots.archive;
        ring.reload_from_disk();
        ring
    }

    fn checksum(&self, bytes: &[u8]) -> Result<[u8; 32], StateFileError> {
        if self.archive.is_some() {
            Ok(Sha256::digest(bytes).into())
        } else {
            state_checksum(bytes).ok_or(StateFileError::Damaged)
        }
    }

    fn decode(&self, bytes: &[u8]) -> Result<(SlotMeta, Vec<u8>), StateFileError> {
        match self.archive {
            Some(codec) => codec.decode(self.rom_sha256, bytes),
            None => decode_file_with_meta(self.rom_sha256, bytes),
        }
    }

    /// Open an existing undo directory (if present). Deletes and moves nothing:
    /// files that are not entries stay where they are and are not counted, and
    /// duplicates past capacity wait for the next step.
    pub fn open(directory: PathBuf, rom_sha256: [u8; 32]) -> Self {
        Self::open_with_policy(directory, rom_sha256, SaveStatePolicy::default())
    }

    pub fn open_with_policy(
        directory: PathBuf,
        rom_sha256: [u8; 32],
        policy: SaveStatePolicy,
    ) -> Self {
        let mut ring = Self::new_with_policy(directory, rom_sha256, policy);
        ring.reload_from_disk();
        ring
    }

    /// Re-scan the undo/redo directory against the current live M1 memory-rule
    /// digest and [`SaveStatePolicy`], preserving any persisted undo/redo
    /// entries that become valid once profile/standalone memory rules are
    /// installed after `open_with_policy`.
    pub fn reload_from_disk(&mut self) {
        self.undo_entries.clear();
        self.redo_entries.clear();
        self.other_versions = 0;

        let mut found = [(StackKind::Undo, Vec::new()), (StackKind::Redo, Vec::new())];
        let entry_names: Vec<String> = if let Some(dir) = &self.confined_dir {
            dir.list_entry_names().unwrap_or_default()
        } else {
            std::fs::read_dir(&self.directory)
                .into_iter()
                .flat_map(|read_dir| read_dir.flatten())
                .filter_map(|item| item.file_name().into_string().ok())
                .collect()
        };
        for name in entry_names {
            for (kind, entries) in &mut found {
                let Some(seq) = parse_seq_name(&name, *kind, self.archive) else {
                    continue;
                };
                match self.verify(*kind, seq) {
                    Ok((meta, _)) => entries.push(UndoEntry { seq, meta }),
                    Err(
                        StateFileError::OtherFormat { .. }
                        | StateFileError::NewerVersion { .. }
                        | StateFileError::Development,
                    ) => self.other_versions += 1,
                    Err(_) => {}
                }
            }
        }
        for (kind, mut entries) in found {
            entries.sort_by_key(|entry| entry.seq);
            let entries = entries.into_iter().map(|entry| HistoryEntry {
                entry,
                contents: None,
                stored_by_this_run: None,
            });
            self.stack_mut(kind).extend(entries);
            while let Some(newest) = self.stack(kind).len().checked_sub(1) {
                if self.usable_now(kind, newest).is_some() {
                    break;
                }
                self.stack_mut(kind).pop_back();
            }
        }
        self.next_seq = self.highest_seq() + 1;
    }

    pub fn set_policy(&mut self, policy: SaveStatePolicy) {
        self.policy = policy;
    }

    pub fn policy(&self) -> &SaveStatePolicy {
        &self.policy
    }

    fn highest_seq(&self) -> u64 {
        [&self.undo_entries, &self.redo_entries]
            .into_iter()
            .filter_map(|stack| Some(stack.back()?.entry.seq))
            .max()
            .unwrap_or(0)
    }

    /// History files another version of fn64 made, found by [`Self::open`].
    /// They stay on disk and are no entries of this version.
    pub fn other_versions(&self) -> usize {
        self.other_versions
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

    fn file_name_for_kind(&self, kind: StackKind, seq: u64) -> String {
        format!("{}{seq}.{}", kind.prefix(), super::extension(self.archive))
    }

    fn path_for_kind(&self, kind: StackKind, seq: u64) -> PathBuf {
        self.directory.join(self.file_name_for_kind(kind, seq))
    }

    fn sync_directory(&self) {
        if let Some(dir) = &self.confined_dir {
            dir.sync();
        } else {
            files::sync_dir(&self.directory);
        }
    }

    fn remove_entry_file(&self, kind: StackKind, seq: u64) -> bool {
        if let Some(dir) = &self.confined_dir {
            dir.unlink(&self.file_name_for_kind(kind, seq)).is_ok()
        } else {
            std::fs::remove_file(self.path_for_kind(kind, seq)).is_ok()
        }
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
        self.renumber_if_needed();
        let staged = self.stage_write(StackKind::Undo, meta, payload)?;
        let entry = staged.entry.clone();
        self.commit_load(staged);
        Ok(entry)
    }

    /// Read and decode the newest *intact* entry in the undo stack without
    /// metadata. Refuses entries carrying a WASM extension checkpoint; use
    /// [`Self::read_newest_with_meta`] when extension checkpoints are present.
    pub fn read_newest(&self) -> Result<(UndoEntry, Vec<u8>), StateFileError> {
        if self.undo_entries.is_empty() {
            return Err(StateFileError::Empty);
        }
        let mut last_err = StateFileError::Empty;
        for entry in self.entries().rev() {
            match self.read_seq(entry.seq) {
                Ok(payload) => return Ok((entry.clone(), payload)),
                Err(error @ StateFileError::ExtensionMetadataRequired) => return Err(error),
                Err(error) => last_err = error,
            }
        }
        Err(last_err)
    }

    /// Read and decode the newest *intact* entry in the undo stack, preserving
    /// its full [`SlotMeta`] including any bit-6 WASM extension checkpoint.
    pub fn read_newest_with_meta(&self) -> Result<(UndoEntry, SlotMeta, Vec<u8>), StateFileError> {
        if self.undo_entries.is_empty() {
            return Err(StateFileError::Empty);
        }
        let mut last_err = StateFileError::Empty;
        for entry in self.entries().rev() {
            match self.read_seq_with_meta(entry.seq) {
                Ok((meta, payload)) => return Ok((entry.clone(), meta, payload)),
                Err(error) => last_err = error,
            }
        }
        Err(last_err)
    }

    /// Read the raw session payload for an undo entry sequence number.
    /// Refuses entries carrying a WASM extension checkpoint.
    pub fn read_seq(&self, seq: u64) -> Result<Vec<u8>, StateFileError> {
        self.read_kind_seq(StackKind::Undo, seq)
    }

    /// Read the full metadata and payload for an undo entry sequence number.
    pub fn read_seq_with_meta(&self, seq: u64) -> Result<(SlotMeta, Vec<u8>), StateFileError> {
        self.read_kind_seq_with_meta(StackKind::Undo, seq)
    }

    /// Read the raw session payload for a redo entry sequence number.
    /// Refuses entries carrying a WASM extension checkpoint.
    pub fn read_redo_seq(&self, seq: u64) -> Result<Vec<u8>, StateFileError> {
        self.read_kind_seq(StackKind::Redo, seq)
    }

    /// Read the full metadata and payload for a redo entry sequence number.
    pub fn read_redo_seq_with_meta(&self, seq: u64) -> Result<(SlotMeta, Vec<u8>), StateFileError> {
        self.read_kind_seq_with_meta(StackKind::Redo, seq)
    }

    fn read_kind_seq(&self, kind: StackKind, seq: u64) -> Result<Vec<u8>, StateFileError> {
        let (meta, payload) = self.read_kind_seq_with_meta(kind, seq)?;
        if meta.extension_checkpoint.is_some() {
            return Err(StateFileError::ExtensionMetadataRequired);
        }
        Ok(payload)
    }

    fn read_kind_seq_with_meta(
        &self,
        kind: StackKind,
        seq: u64,
    ) -> Result<(SlotMeta, Vec<u8>), StateFileError> {
        let bytes = self.read_entry_bytes(kind, seq)?;
        self.decode(&bytes)
    }

    fn read_entry_bytes(&self, kind: StackKind, seq: u64) -> Result<Vec<u8>, StateFileError> {
        if let Some(dir) = &self.confined_dir {
            let file = dir
                .open_read(&self.file_name_for_kind(kind, seq))
                .map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound => StateFileError::Empty,
                    _ => error.into(),
                })?;
            let mut bytes = Vec::new();
            file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_FILE_BYTES {
                return Err(StateFileError::Damaged);
            }
            Ok(bytes)
        } else {
            read_regular_file(&self.path_for_kind(kind, seq))
        }
    }

    fn safety_capture(&self) -> SafetyCapture {
        if self.archive.is_some() {
            fn64_abi::save_state::capture_detached
        } else {
            fn64_abi::save_state::capture_with_extension
        }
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
        self.load_with_undo_and_extension(target, None, safety_meta, before_apply_backup)
    }

    /// Extension-aware [`Self::load_with_undo`] carrying a pre-validated
    /// [`PreparedExtensionRestore`] for the target state and capturing the
    /// live extension checkpoint alongside the post-settlement safety snapshot.
    pub fn load_with_undo_and_extension<E>(
        &mut self,
        target: LoadableState,
        target_extension: Option<PreparedExtensionRestore>,
        safety_meta: SlotMeta,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<UndoEntry, UndoLoadError<E>> {
        settle_for_with_extension(&target, target_extension.as_ref())
            .map_err(UndoLoadError::Restore)?;
        self.renumber_if_needed();
        let staged = self.run_restore_transaction(
            target,
            target_extension,
            StackKind::Undo,
            safety_meta,
            self.safety_capture(),
            before_apply_backup,
        )?;
        let entry = staged.entry.clone();
        self.commit_load(staged);
        Ok(entry)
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
        settle_for_with_extension(&target, None).map_err(UndoLoadError::Restore)?;
        self.renumber_if_needed();
        let staged = self.run_restore_transaction(
            target,
            None,
            StackKind::Undo,
            safety_meta,
            move || {
                capture_safety().map(|bytes| (bytes, fn64_abi::extension::current_checkpoint()))
            },
            before_apply_backup,
        )?;
        let entry = staged.entry.clone();
        self.commit_load(staged);
        Ok(entry)
    }

    /// Step back to the newest undo entry this session can take, moving the
    /// replaced live state onto the redo stack. Skipped entries stay on disk
    /// and are counted in the [`UndoOutcome`].
    pub fn undo_load<E>(
        &mut self,
        safety_meta: SlotMeta,
        save_files: impl SaveFiles<Error = E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        self.step_history(
            StackKind::Undo,
            safety_meta,
            self.safety_capture(),
            save_files,
        )
    }

    /// Same as [`Self::undo_load`] with an injectable safety-capture function
    /// for fault-injection tests.
    pub fn undo_load_with_capture<E>(
        &mut self,
        safety_meta: SlotMeta,
        mut capture_safety: impl FnMut() -> Result<Vec<u8>, SaveStateError>,
        save_files: impl SaveFiles<Error = E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        self.step_history(
            StackKind::Undo,
            safety_meta,
            move || {
                capture_safety().map(|bytes| (bytes, fn64_abi::extension::current_checkpoint()))
            },
            save_files,
        )
    }

    /// Step forward to the newest redo entry this session can take, moving the replaced live
    /// state back onto the undo stack.
    pub fn redo_load<E>(
        &mut self,
        safety_meta: SlotMeta,
        save_files: impl SaveFiles<Error = E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        self.step_history(
            StackKind::Redo,
            safety_meta,
            self.safety_capture(),
            save_files,
        )
    }

    /// Same as [`Self::redo_load`] with an injectable safety-capture function
    /// for fault-injection tests.
    pub fn redo_load_with_capture<E>(
        &mut self,
        safety_meta: SlotMeta,
        mut capture_safety: impl FnMut() -> Result<Vec<u8>, SaveStateError>,
        save_files: impl SaveFiles<Error = E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        self.step_history(
            StackKind::Redo,
            safety_meta,
            move || {
                capture_safety().map(|bytes| (bytes, fn64_abi::extension::current_checkpoint()))
            },
            save_files,
        )
    }

    /// Step along `source` (`Undo` -> store replaced on `Redo`, or `Redo` ->
    /// store replaced on `Undo`). An error leaves the session and the contents of
    /// every file as they were; if no entry fits, their names too.
    fn step_history<E>(
        &mut self,
        source: StackKind,
        safety_meta: SlotMeta,
        mut capture_safety: impl FnMut() -> Result<(Vec<u8>, Option<ExtensionCheckpoint>), SaveStateError>,
        mut save_files: impl SaveFiles<Error = E>,
    ) -> Result<UndoOutcome, UndoLoadError<E>> {
        let dest = match source {
            StackKind::Undo => StackKind::Redo,
            StackKind::Redo => StackKind::Undo,
        };
        if self.stack(source).is_empty() {
            return Err(match source {
                StackKind::Undo => UndoLoadError::Empty,
                StackKind::Redo => UndoLoadError::NothingToRedo,
            });
        }

        let mut damaged = 0;
        let mut unrestorable = 0;
        let mut reason = String::new();
        let mut older = self.stack(source).len();
        while let Some(idx) = older.checked_sub(1) {
            older = idx;
            let mut seq = self.stack(source)[idx].entry.seq;
            let (meta, target, checksum) = match self.read_state(source, seq) {
                Ok(read) => read,
                Err(error) => {
                    match error {
                        StateFileError::OtherFormat { .. }
                        | StateFileError::NewerVersion { .. }
                        | StateFileError::Development
                        | StateFileError::Timing(_)
                        | StateFileError::MemoryRulesMismatch
                        | StateFileError::ModProfileMismatch
                        | StateFileError::ExtensionMismatch => unrestorable += 1,
                        _ => damaged += 1,
                    }
                    reason = error.to_string();
                    continue;
                }
            };
            let prepared_extension = match prepare_extension_restore_from_meta(&meta, &self.policy) {
                Ok(prep) => prep,
                Err(error) => {
                    unrestorable += 1;
                    reason = error.to_string();
                    continue;
                }
            };
            let restored_saves = InGameSaves::of(&target);
            let ready = target
                .check()
                .map_err(UndoLoadError::Restore)
                .and_then(|()| {
                    save_files
                        .check(&target)
                        .map_err(UndoLoadError::BeforeApply)
                })
                .and_then(|()| {
                    settle_for_with_extension(&target, prepared_extension.as_ref())
                        .map_err(UndoLoadError::Restore)
                });
            let attempt = ready.and_then(|()| {
                // Entries keep their order but not always their number, and one
                // that went bad leaves the stack.
                let dropped = self.renumber_if_needed();
                let gone_below = |at: &&(StackKind, usize)| at.0 == source && at.1 < idx;
                older = idx - dropped.iter().filter(gone_below).count();
                if !dropped.contains(&(source, idx)) {
                    seq = self.stack(source)[older].entry.seq;
                }
                self.run_restore_transaction(
                    target,
                    prepared_extension,
                    dest,
                    safety_meta.clone(),
                    &mut capture_safety,
                    |next| save_files.back_up(next),
                )
            });
            let staged = match attempt {
                Ok(staged) => staged,
                Err(UndoLoadError::Restore(
                    error @ (SaveStateError::Malformed(_)
                    | SaveStateError::Incompatible(_)
                    | SaveStateError::Renderer(_)),
                )) => {
                    unrestorable += 1;
                    reason = error.to_string();
                    continue;
                }
                Err(error) => return Err(error),
            };

            // The replaced state is on disk and the restored one is live. The
            // restored file is the only durable copy of its saves until
            // `persist` succeeds.
            fn64_abi::memory_rules::restore_fired_write_once_sequence_numbers(
                &meta.memory_rules_fired_sequences,
            );
            let not_persisted = save_files.persist(&restored_saves).err();
            self.stack_mut(source).truncate(older);
            let restored = SeenFile {
                kind: source,
                seq,
                state_checksum: checksum,
            };
            if not_persisted.is_none() && self.holds(&restored) {
                let _ = self.remove_entry_file(source, seq);
                self.sync_directory();
            }
            let stored = staged.entry.clone();
            self.push_stored(dest, staged);
            return Ok(UndoOutcome {
                stored,
                skipped_damaged: damaged,
                skipped_unrestorable: unrestorable,
                not_persisted: not_persisted.map(|error| error.to_string()),
            });
        }

        // Nothing here loads now, so stop offering it; the files stay.
        self.stack_mut(source).clear();
        Err(if unrestorable == 0 {
            UndoLoadError::AllDamaged {
                skipped: damaged,
                reason,
            }
        } else {
            UndoLoadError::NoneRestorable {
                damaged,
                unrestorable,
                reason,
            }
        })
    }

    fn run_restore_transaction<E>(
        &mut self,
        target: LoadableState,
        target_extension: Option<PreparedExtensionRestore>,
        dest: StackKind,
        mut safety_meta: SlotMeta,
        capture_safety: impl FnOnce() -> Result<(Vec<u8>, Option<ExtensionCheckpoint>), SaveStateError>,
        before_apply_backup: impl FnOnce(&LoadableState) -> Result<(), E>,
    ) -> Result<StagedEntry, UndoLoadError<E>> {
        let mut staged: Option<StagedEntry> = None;
        let result = restore_session_with_extension(target, target_extension, |state| {
            let (captured, captured_extension) =
                capture_safety().map_err(HookError::SafetyCapture)?;
            if safety_meta.saved_at_unix_ms.is_none() {
                safety_meta.saved_at_unix_ms = now_unix_ms();
            }
            if safety_meta.play_time_secs.is_none() {
                safety_meta.play_time_secs = Some(fn64_abi::sim_time() / MASTER_CLOCK_HZ);
            }
            // Capture the active memory-rules manifest digest, WriteOnce
            // fired latches, mod-profile policy, and 340-byte extension
            // checkpoint AFTER settlement, at the exact instant `captured` was
            // snapshotted, so any WriteOnce or extension event that fired during
            // settlement is recorded in the safety entry.
            safety_meta = safety_meta
                .with_live_memory_rules()
                .with_mod_profile(self.policy.mod_profile)
                .with_extension_checkpoint(captured_extension);
            let written = self
                .stage_write(dest, safety_meta, &captured)
                .map_err(HookError::SafetyStore)?;
            let written = staged.insert(written);
            before_apply_backup(state).map_err(HookError::BeforeApply)?;
            // Applying the target ends the only other copy of the live saves.
            if !self.holds(&written.file) {
                let changed = io::Error::other("another program changed it before the load");
                return Err(HookError::SafetyStore(changed.into()));
            }
            Ok(())
        });

        match result {
            Ok(()) => Ok(staged.expect("before_apply ran before Ok")),
            Err(error) => {
                if let Some(staged) = staged {
                    self.withdraw(&staged);
                }
                Err(error.into())
            }
        }
    }

    /// Publish a new entry under a free number.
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
        let bytes = match self.archive {
            Some(codec) => codec.encode(self.rom_sha256, &meta, payload)?,
            None => encode_file_with_meta(self.rom_sha256, &meta, payload),
        };
        let state_checksum = self.checksum(&bytes)?;
        loop {
            let first_reserved_seq = self.free_seqs(moved_below + 1)?;
            let seq = first_reserved_seq + moved_below;
            let write_res = if let Some(dir) = &self.confined_dir {
                dir.write_new(&self.file_name_for_kind(kind, seq), &bytes)
            } else {
                let path = self.path_for_kind(kind, seq);
                files::write_new(&path, &bytes)
            };
            match write_res {
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists && self.is_taken(seq) => {}
                written => {
                    written?;
                    return Ok(StagedEntry {
                        entry: UndoEntry { seq, meta },
                        file: SeenFile {
                            kind,
                            seq,
                            state_checksum,
                        },
                        first_reserved_seq,
                    });
                }
            }
        }
    }

    /// First of `count` consecutive numbers at or above `next_seq` that no undo
    /// or redo file uses.
    fn free_seqs(&self, count: u64) -> Result<u64, StateFileError> {
        let mut first = self.next_seq;
        while let Some(last) = first.checked_add(count - 1).filter(|last| *last <= MAX_SEQ) {
            match (first..=last).rev().find(|seq| self.is_taken(*seq)) {
                Some(used) => first = used + 1,
                None => return Ok(first),
            }
        }
        Err(io::Error::other("no undo history number is left").into())
    }

    fn is_taken(&self, seq: u64) -> bool {
        if let Some(dir) = &self.confined_dir {
            [StackKind::Undo, StackKind::Redo]
                .into_iter()
                .any(|kind| dir.entry_exists(&self.file_name_for_kind(kind, seq)))
        } else {
            [StackKind::Undo, StackKind::Redo]
                .into_iter()
                .any(|kind| self.path_for_kind(kind, seq).symlink_metadata().is_ok())
        }
    }

    /// If an entry's number leaves no room above it, give every entry the
    /// lowest free number that keeps the order, one after the other from the
    /// oldest. So the next run finds the same order wherever this stops: every
    /// entry still to come has a higher number. A stop can leave one entry under
    /// both its old and its new number, and the next run then offers that step
    /// twice. Returns where the entries it dropped as unusable stood.
    fn renumber_if_needed(&mut self) -> Vec<(StackKind, usize)> {
        if self.next_seq <= RENUMBER_ABOVE {
            return Vec::new();
        }
        let mut order: Vec<(u64, StackKind, usize)> = [StackKind::Undo, StackKind::Redo]
            .into_iter()
            .flat_map(|kind| {
                let entries = self.stack(kind).iter().enumerate();
                entries.map(move |(idx, held)| (held.entry.seq, kind, idx))
            })
            .collect();
        order.sort_by_key(|(seq, ..)| *seq);
        let mut dropped = Vec::new();
        let mut free = 1;
        for (seq, kind, idx) in order {
            let Some(contents) = self.usable_now(kind, idx) else {
                dropped.push((kind, idx));
                continue;
            };
            let old = SeenFile {
                kind,
                seq,
                state_checksum: contents.state_checksum,
            };
            while free < seq && self.is_taken(free) {
                free += 1;
            }
            let new = SeenFile { seq: free, ..old };
            let kept = if free < seq && self.link(&old, &new) {
                self.finish_renumbering(old, new)
            } else {
                old
            };
            self.stack_mut(kind)[idx].entry.seq = kept.seq;
            free = kept.seq + 1;
        }
        dropped.sort_by_key(|(_, idx)| std::cmp::Reverse(*idx));
        for (kind, idx) in &dropped {
            self.stack_mut(*kind).remove(*idx);
        }
        self.next_seq = self.highest_seq() + 1;
        dropped
    }

    /// First half of a move: give the file its new name. `false` if that name is
    /// taken or cannot be made; the file then keeps only its old one.
    fn link(&self, old: &SeenFile, new: &SeenFile) -> bool {
        if let Some(dir) = &self.confined_dir {
            let old_name = self.file_name_for_kind(old.kind, old.seq);
            let new_name = self.file_name_for_kind(new.kind, new.seq);
            dir.link_new(&old_name, &new_name).is_ok()
        } else {
            let [old, new] = [old, new].map(|file| self.path_for_kind(file.kind, file.seq));
            files::link_new(&old, &new).is_ok()
        }
    }

    /// Second half of the moves, once the new names are durable. A stop in
    /// between leaves a file under both names, never under none. Returns the
    /// moves whose new name went bad; the entry is still under its old one.
    fn finish_moves(&self, moves: Vec<(SeenFile, SeenFile)>) -> Vec<(SeenFile, SeenFile)> {
        if moves.is_empty() {
            return moves;
        }
        self.sync_directory();
        let undone = moves
            .into_iter()
            .filter(|(old, new)| !self.retire(old, new) && !self.holds(new) && self.holds(old))
            .collect();
        self.sync_directory();
        undone
    }

    /// Remove `old` once `new` is durable and return the one the entry is under.
    /// If `old` cannot go, `new` goes instead: left behind, the higher number
    /// would put this entry above newer ones in the next run.
    fn finish_renumbering(&self, old: SeenFile, new: SeenFile) -> SeenFile {
        self.sync_directory();
        let moved = self.retire(&old, &new) || !self.holds(&old);
        if !moved {
            self.retire(&new, &old);
        }
        self.sync_directory();
        if moved {
            new
        } else {
            old
        }
    }

    /// Delete `file` because `survivor` holds what it held, hashing both first.
    /// `false`, with the file kept, if either changed since it was seen.
    fn retire(&self, file: &SeenFile, survivor: &SeenFile) -> bool {
        #[cfg(test)]
        super::tests::run_before_removal();
        self.holds(survivor)
            && self.holds(file)
            && self.remove_entry_file(file.kind, file.seq)
    }

    /// Remove an entry whose step failed, unless its file is no longer the one
    /// this step published.
    fn withdraw(&self, staged: &StagedEntry) {
        if self.holds(&staged.file) {
            let _ = self.remove_entry_file(staged.file.kind, staged.file.seq);
        }
    }

    /// Whether the file holds the same intact session bytes right now.
    fn holds(&self, file: &SeenFile) -> bool {
        self.verify(file.kind, file.seq)
            .is_ok_and(|(_, now)| now == file.state_checksum)
    }

    fn commit_load(&mut self, staged: StagedEntry) {
        // Redo entries hold play the player undid, possibly the newest in-game
        // save. Popping from the top puts the state played last just below the
        // new entry.
        let mut seq = staged.first_reserved_seq;
        let mut not_moved = VecDeque::new();
        let mut moves = Vec::new();
        while let Some(top) = self.redo_entries.len().checked_sub(1) {
            let contents = self.usable_now(StackKind::Redo, top);
            let mut undone = self.redo_entries.pop_back().expect("top exists");
            let Some(contents) = contents else {
                continue;
            };
            let old = SeenFile {
                kind: StackKind::Redo,
                seq: undone.entry.seq,
                state_checksum: contents.state_checksum,
            };
            let new = SeenFile {
                kind: StackKind::Undo,
                seq,
                ..old
            };
            if self.link(&old, &new) {
                undone.entry.seq = seq;
                self.undo_entries.push_back(undone);
                moves.push((old, new));
            } else {
                not_moved.push_front(undone);
            }
            seq += 1;
        }
        for (old, new) in self.finish_moves(moves) {
            let moved = |held: &HistoryEntry| held.entry.seq == new.seq;
            if let Some(idx) = self.undo_entries.iter().position(moved) {
                let mut undone = self.undo_entries.remove(idx).expect("position exists");
                undone.entry.seq = old.seq;
                not_moved.push_back(undone);
            }
        }
        not_moved
            .make_contiguous()
            .sort_by_key(|held| held.entry.seq);
        self.redo_entries = not_moved;
        self.push_stored(StackKind::Undo, staged);
    }

    fn push_stored(&mut self, kind: StackKind, staged: StagedEntry) {
        self.next_seq = staged.entry.seq + 1;
        self.stack_mut(kind).push_back(HistoryEntry {
            entry: staged.entry,
            contents: None,
            stored_by_this_run: Some(staged.file.state_checksum),
        });
        self.trim(kind);
    }

    /// Verify file type and contents through the selected archive reader.
    fn verify(&self, kind: StackKind, seq: u64) -> Result<(SlotMeta, [u8; 32]), StateFileError> {
        if let Some(dir) = &self.confined_dir {
            let file = dir
                .open_read(&self.file_name_for_kind(kind, seq))
                .map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound => StateFileError::Empty,
                    _ => error.into(),
                })?;
            super::verify(self.archive, self.rom_sha256, file)
        } else {
            let path = self.path_for_kind(kind, seq);
            require_regular_file(&path)?;
            super::verify(self.archive, self.rom_sha256, std::fs::File::open(path)?)
        }
    }

    /// The session in a file and the state SHA-256 of the bytes it came from.
    fn read_state(
        &self,
        kind: StackKind,
        seq: u64,
    ) -> Result<(SlotMeta, LoadableState, [u8; 32]), StateFileError> {
        let bytes = self.read_entry_bytes(kind, seq)?;
        let (meta, payload) = self.decode(&bytes)?;
        super::check_save_state_policy(&meta, &self.policy)?;
        let checksum = self.checksum(&bytes)?;
        let state = LoadableState::decode(&payload).map_err(|_| StateFileError::Damaged)?;
        Ok((meta, state, checksum))
    }

    /// What the entry holds on disk at this moment, or `None` if the file is
    /// not usable. The file is hashed on every call and its metadata policy is
    /// re-validated even when the checksum cache hits. The detached session
    /// is reconstructed only if those bytes were not read before.
    fn usable_now(&mut self, kind: StackKind, idx: usize) -> Option<Contents> {
        let held = &self.stack(kind)[idx];
        let seq = held.entry.seq;
        if let Some(contents) = held.contents {
            let (meta, now) = self.verify(kind, seq).ok()?;
            if now == contents.state_checksum {
                super::check_save_state_policy(&meta, &self.policy).ok()?;
                return Some(contents);
            }
        }
        let read = self.read_state(kind, seq).ok();
        let contents = read.map(|(_, state, state_checksum)| Contents {
            state_checksum,
            in_game_saves: InGameSaves::of(&state).digest(),
        });
        self.stack_mut(kind)[idx].contents = contents;
        contents
    }

    /// Delete duplicates older than the newest usable entries of `kind`.
    /// Entries found unusable leave the stack; their files stay.
    fn trim(&mut self, kind: StackKind) {
        if self.stack(kind).len() <= kind.capacity() {
            return;
        }
        let mut older = self.stack(kind).len();
        let mut newest = 0;
        while newest < kind.capacity() {
            let Some(idx) = older.checked_sub(1) else {
                return;
            };
            older = idx;
            if self.usable_now(kind, idx).is_some() {
                newest += 1;
            } else {
                self.stack_mut(kind).remove(idx);
            }
        }
        let mut removed = false;
        let mut reads_left = OLD_ENTRIES_READ_PER_STEP;
        let mut idx = 0;
        while idx < older {
            let known = match self.stack(kind)[idx].contents {
                None if reads_left == 0 => {
                    idx += 1;
                    continue;
                }
                None => {
                    reads_left -= 1;
                    self.usable_now(kind, idx)
                }
                known => known,
            };
            let Some(known) = known else {
                self.stack_mut(kind).remove(idx);
                older -= 1;
                continue;
            };
            let duplicate = SeenFile {
                kind,
                seq: self.stack(kind)[idx].entry.seq,
                state_checksum: known.state_checksum,
            };
            if self
                .find_copy(kind, idx, known.in_game_saves)
                .is_some_and(|copy| self.retire(&duplicate, &copy))
            {
                self.stack_mut(kind).remove(idx);
                older -= 1;
                removed = true;
            } else {
                idx += 1;
            }
        }
        if removed {
            self.sync_directory();
        }
    }

    /// Another entry this run stored that holds `saves`.
    fn find_copy(&mut self, kind: StackKind, idx: usize, saves: [u8; 32]) -> Option<SeenFile> {
        for other_kind in [StackKind::Undo, StackKind::Redo] {
            for other in (0..self.stack(other_kind).len()).rev() {
                let held = &self.stack(other_kind)[other];
                let may_match = (other_kind, other) != (kind, idx)
                    && held.stored_by_this_run.is_some()
                    && held
                        .contents
                        .is_none_or(|known| known.in_game_saves == saves);
                let (seq, stored) = (held.entry.seq, held.stored_by_this_run);
                if !may_match {
                    continue;
                }
                let now = self.usable_now(other_kind, other);
                if let Some(now) = now
                    .filter(|now| now.in_game_saves == saves && Some(now.state_checksum) == stored)
                {
                    return Some(SeenFile {
                        kind: other_kind,
                        seq,
                        state_checksum: now.state_checksum,
                    });
                }
            }
        }
        None
    }
}

/// Links are refused: the file one points to may be another entry, or gone
/// after the next deletion.
fn require_regular_file(path: &Path) -> Result<(), StateFileError> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(StateFileError::NotAState),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(StateFileError::Empty),
        Err(error) => Err(error.into()),
    }
}

fn read_regular_file(path: &Path) -> Result<Vec<u8>, StateFileError> {
    require_regular_file(path)?;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(StateFileError::Damaged);
    }
    Ok(bytes)
}

/// The sequence number in a name exactly as [`UndoRing::path_for_kind`] writes
/// it. Any other spelling would name a different file when read back.
fn parse_seq_name(name: &str, kind: StackKind, archive: super::Archive) -> Option<u64> {
    let digits = name
        .strip_prefix(kind.prefix())?
        .strip_suffix(super::extension(archive))?
        .strip_suffix('.')?;
    let seq = digits.parse::<u64>().ok()?;
    (seq <= MAX_SEQ && seq.to_string() == digits).then_some(seq)
}
