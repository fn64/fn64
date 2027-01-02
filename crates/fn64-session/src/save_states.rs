//! Save-state files: four slots per ROM, named by the normalized ROM digest.
//!
//! The desktop host supplies the F26 archive codec. Private boot-cache and
//! diagnostic checkpoints keep the same-build ABI envelope. An archive slot
//! never interprets an old checkpoint as a console state.

mod cut;
mod extension;
mod files;
mod lock;
mod meta;
mod profile;
pub mod projection;
pub use cut::CaptureWait;
mod undo;

pub use extension::{
    prepare_extension_restore_from_meta, validate_extension_checkpoint_policy,
    ExtensionCheckpoint, ExtensionCheckpointError, PreparedExtensionRestore,
    EXTENSION_CHECKPOINT_LEN, EXTENSION_CHECKPOINT_VERSION,
};

use fn64_abi::save_state::{blocker, load_blocker, FORMAT_VERSION};
pub use fn64_abi::save_state::{LoadableState, SaveBlocker, SaveStateError};
pub use files::{write_atomically, write_new};
pub use lock::{StatesLock, StatesLockError};
pub use meta::{
    archive_other_format, decode_file_with_meta, encode_file_with_meta, read_file_meta, SlotMeta,
    SlotThumbnail, MASTER_CLOCK_HZ, THUMBNAIL_HEIGHT, THUMBNAIL_RGBA_LEN, THUMBNAIL_WIDTH,
};
pub use profile::{validate_slot_meta_policy, ModProfileStatePolicy, SaveStatePolicy};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
pub use undo::{
    InGameSaves, SaveFiles, UndoEntry, UndoLoadError, UndoOutcome, UndoRing, REDO_RING_CAPACITY,
    UNDO_RING_CAPACITY,
};

const MAGIC: [u8; 8] = *b"fn64stat";
/// Far above any real payload; bounds what a crafted file can make us inflate.
const MAX_PAYLOAD_BYTES: u64 = 64 << 20;
/// Bounds what a damaged file can make us read. A real payload compresses.
const MAX_FILE_BYTES: u64 = MAX_PAYLOAD_BYTES;
/// Two NTSC fields of master cycles. An RDP batch or interrupt delivery that
/// blocks a save clears well inside one.
const MAX_SETTLE_CYCLES: u64 = 2 * 93_750_000 / 60;

/// One of the four save slots of a game.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StateSlot {
    #[default]
    One,
    Two,
    Three,
    Four,
}

impl StateSlot {
    pub const ALL: [Self; 4] = [Self::One, Self::Two, Self::Three, Self::Four];

    pub const fn index(self) -> usize {
        self as usize
    }

    /// The number players see, from 1.
    pub const fn number(self) -> usize {
        self.index() + 1
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StateFileError {
    #[error("This save needs a newer fn64 ({kind} {found}). Update fn64 to load it.")]
    NewerVersion { kind: &'static str, found: u32 },
    #[error("Development states cannot be loaded. Use Recover to copy the in-game save.")]
    Development,
    #[error("This archive holds in-game saves only.")]
    MediaOnly,
    #[error("This save uses incompatible timing settings: {0}")]
    Timing(String),
    #[error("{0}")]
    Archive(String),
    #[error("the slot is empty")]
    Empty,
    #[error("this file is not an fn64 save state")]
    NotAState,
    #[error(
        "{} version of fn64 made this save state (format {found}; this version reads format \
         {FORMAT_VERSION})",
        if *found < FORMAT_VERSION { "an older" } else { "a newer" }
    )]
    OtherFormat { found: u32 },
    #[error("this save state belongs to another game")]
    OtherRom,
    #[error("this save state was made with different active memory rules")]
    MemoryRulesMismatch,
    #[error("this save state belongs to another mod profile or simulation policy")]
    ModProfileMismatch,
    #[error("this save state belongs to another WASM extension or incompatible memory range")]
    ExtensionMismatch,
    #[error("this save state carries a WASM extension checkpoint and cannot be read or written without metadata")]
    ExtensionMetadataRequired,
    #[error("this save state is damaged")]
    Damaged,
    #[error("save state file: {0}")]
    Io(#[from] io::Error),
}

/// Verify that a save-state header's active memory-rules manifest digest
/// matches the live session's active simulation rules digest.
pub fn validate_memory_rules_digest(
    saved: Option<[u8; 32]>,
    live: Option<[u8; 32]>,
) -> Result<(), StateFileError> {
    if saved == live {
        Ok(())
    } else {
        Err(StateFileError::MemoryRulesMismatch)
    }
}

/// Verify that `meta` matches the calling thread's active simulation memory
/// rules, live WASM extension (if any), and explicit [`SaveStatePolicy`]
/// before restoring a save state.
pub fn check_save_state_policy(
    meta: &SlotMeta,
    policy: &SaveStatePolicy,
) -> Result<(), StateFileError> {
    validate_slot_meta_policy(
        meta,
        fn64_abi::memory_rules::active_simulation_rules_digest(),
        policy,
    )?;
    validate_extension_checkpoint_policy(
        meta.extension_checkpoint.as_ref(),
        policy.extension_digest,
        true,
    )
}

/// Verify that `meta` matches the calling thread's active simulation memory
/// rules before restoring a save state (unprofiled default policy).
pub fn check_memory_rules_compatibility(meta: &SlotMeta) -> Result<(), StateFileError> {
    check_save_state_policy(meta, &SaveStatePolicy::default())
}

/// Wrap a captured session for `rom_sha256`.
pub fn encode_file(rom_sha256: [u8; 32], payload: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let compressed = encoder
        .write_all(payload)
        .and_then(|()| encoder.finish())
        .expect("compressing into memory cannot fail");
    [
        &MAGIC[..],
        &FORMAT_VERSION.to_le_bytes(),
        &rom_sha256,
        &Sha256::digest(&compressed),
        &compressed,
    ]
    .concat()
}

/// The captured session inside `file`, if it is an intact state of this ROM.
/// Accepts both legacy `fn64stat` files and metadata-bearing `fn64sta2` files,
/// but refuses files carrying a WASM extension checkpoint so callers cannot
/// silently strip bit-6 metadata (use [`decode_file_with_meta`] instead).
pub fn decode_file(rom_sha256: [u8; 32], file: &[u8]) -> Result<Vec<u8>, StateFileError> {
    let (meta, payload) = decode_file_with_meta(rom_sha256, file)?;
    if meta.extension_checkpoint.is_some() {
        return Err(StateFileError::ExtensionMetadataRequired);
    }
    Ok(payload)
}

pub(super) fn decode_v1_payload(
    rom_sha256: [u8; 32],
    rest: &[u8],
) -> Result<Vec<u8>, StateFileError> {
    let (version, rest) = rest.split_first_chunk().ok_or(StateFileError::Damaged)?;
    let found = u32::from_le_bytes(*version);
    if found != FORMAT_VERSION {
        return Err(StateFileError::OtherFormat { found });
    }
    let (saved_rom, rest) = rest.split_first_chunk::<32>().ok_or(StateFileError::Damaged)?;
    if *saved_rom != rom_sha256 {
        return Err(StateFileError::OtherRom);
    }
    let (checksum, compressed) = rest.split_first_chunk::<32>().ok_or(StateFileError::Damaged)?;
    if Sha256::digest(compressed)[..] != checksum[..] {
        return Err(StateFileError::Damaged);
    }
    let mut payload = Vec::new();
    flate2::read::ZlibDecoder::new(compressed)
        .take(MAX_PAYLOAD_BYTES + 1)
        .read_to_end(&mut payload)
        .map_err(|_| StateFileError::Damaged)?;
    if payload.len() as u64 > MAX_PAYLOAD_BYTES {
        return Err(StateFileError::Damaged);
    }
    Ok(payload)
}

/// Summary of one slot file on disk for card rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotSummary {
    pub meta: SlotMeta,
    /// `true` when header, metadata, and payload checksums match this ROM and
    /// format version; `false` for damaged or incompatible files left on disk.
    pub loadable: bool,
}

/// Desktop file policy supplied by the host that owns the container codec.
/// The internal checkpoint envelope remains separate for diagnostic callers.
pub trait StateArchive: std::fmt::Debug + Send + Sync {
    fn encode(
        &self,
        rom: [u8; 32],
        meta: &SlotMeta,
        owners: &[u8],
    ) -> Result<Vec<u8>, StateFileError>;
    fn decode(&self, rom: [u8; 32], bytes: &[u8]) -> Result<(SlotMeta, Vec<u8>), StateFileError>;
    fn metadata(&self, rom: [u8; 32], bytes: &[u8]) -> Result<SlotMeta, StateFileError>;
}

type Archive = Option<&'static dyn StateArchive>;

fn extension(archive: Archive) -> &'static str {
    if archive.is_some() {
        "fn64save"
    } else {
        "checkpoint"
    }
}

pub fn read_bounded(file: std::fs::File) -> Result<Vec<u8>, StateFileError> {
    if file.metadata()?.len() > MAX_FILE_BYTES {
        return Err(StateFileError::Damaged);
    }
    // Keep the stream limit too. A writer can extend the file after stat.
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(StateFileError::Damaged);
    }
    Ok(bytes)
}

fn verify(
    archive: Archive,
    rom: [u8; 32],
    file: std::fs::File,
) -> Result<(SlotMeta, [u8; 32]), StateFileError> {
    if let Some(codec) = archive {
        let bytes = read_bounded(file)?;
        Ok((codec.metadata(rom, &bytes)?, Sha256::digest(&bytes).into()))
    } else {
        meta::verify_opened_file_integrity_and_meta(rom, file)
    }
}

/// The slots of one game, optionally using the desktop archive format.
#[derive(Clone, Debug)]
pub struct StateSlots {
    archive: Archive,
    directory: PathBuf,
    rom_sha256: [u8; 32],
    policy: SaveStatePolicy,
    confined_rom_dir: Option<Arc<files::PinnedStateDir>>,
    confined_undo_dir: Option<Arc<files::PinnedStateDir>>,
}

impl StateSlots {
    pub fn new(states_dir: &Path, rom_sha256: [u8; 32]) -> Self {
        let digest: String = rom_sha256.iter().map(|byte| format!("{byte:02x}")).collect();
        Self {
            archive: None,
            directory: states_dir.join(digest),
            rom_sha256,
            policy: SaveStatePolicy::default(),
            confined_rom_dir: None,
            confined_undo_dir: None,
        }
    }

    fn new_confined(
        states_dir: &Path,
        rom_sha256: [u8; 32],
        rom_dir: Arc<files::PinnedStateDir>,
        undo_dir: Arc<files::PinnedStateDir>,
    ) -> Self {
        let digest: String = rom_sha256.iter().map(|byte| format!("{byte:02x}")).collect();
        Self {
            archive: None,
            directory: states_dir.join(digest),
            rom_sha256,
            policy: SaveStatePolicy::default(),
            confined_rom_dir: Some(rom_dir),
            confined_undo_dir: Some(undo_dir),
        }
    }

    pub fn uses_archive(&self) -> bool {
        self.archive.is_some()
    }

    pub fn with_archive(mut self, archive: &'static dyn StateArchive) -> Self {
        self.archive = Some(archive);
        self
    }

    pub fn with_policy(mut self, policy: SaveStatePolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn set_policy(&mut self, policy: SaveStatePolicy) {
        self.policy = policy;
    }

    pub fn policy(&self) -> &SaveStatePolicy {
        &self.policy
    }

    fn slot_file_name(&self, slot: StateSlot) -> String {
        format!("slot-{}.{}", slot.number(), extension(self.archive))
    }

    pub fn path(&self, slot: StateSlot) -> PathBuf {
        self.directory.join(self.slot_file_name(slot))
    }

    pub fn undo_dir(&self) -> PathBuf {
        self.directory.join("undo")
    }

    /// Open the paired [`UndoRing`] for this ROM, preserving pinned directory
    /// confinement when these slots were opened via [`StatesLock::slots_confined`].
    pub fn open_undo_ring(&self) -> UndoRing {
        UndoRing::open_for_slots(self)
    }

    pub fn recovery_source(&self, slot: StateSlot) -> Result<Vec<u8>, StateFileError> {
        read_bounded(self.open_slot_read(slot)?)
    }

    /// Never replace a previous recovery, slot, or development file.
    pub fn publish_recovery(
        &self,
        slot: StateSlot,
        bytes: &[u8],
    ) -> Result<String, StateFileError> {
        let name = format!("slot-{}.recovered.fn64save", slot.number());
        match &self.confined_rom_dir {
            Some(dir) => dir.write_new(&name, bytes)?,
            None => files::write_new(&self.directory.join(&name), bytes)?,
        }
        Ok(name)
    }

    pub fn rom_sha256(&self) -> [u8; 32] {
        self.rom_sha256
    }

    fn open_slot_read(&self, slot: StateSlot) -> Result<std::fs::File, StateFileError> {
        let open = |name: &str| match &self.confined_rom_dir {
            Some(dir) => dir.open_read(name),
            None => std::fs::File::open(self.directory.join(name)),
        };
        let res = match open(&self.slot_file_name(slot)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.archive.is_some() => {
                open(&format!("slot-{}.fn64state", slot.number()))
            }
            other => other,
        };
        res.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => StateFileError::Empty,
            _ => error.into(),
        })
    }

    /// When each slot was last saved; `None` for an empty one.
    pub fn saved_at(&self) -> [Option<SystemTime>; 4] {
        StateSlot::ALL.map(|slot| {
            if let Some(dir) = &self.confined_rom_dir {
                dir.open_read(&self.slot_file_name(slot))
                    .ok()?
                    .metadata()
                    .ok()?
                    .modified()
                    .ok()
            } else {
                std::fs::metadata(self.path(slot)).ok()?.modified().ok()
            }
        })
    }

    /// Read card metadata for every slot. A file that fails verification still
    /// yields `Some` with its filesystem timestamp so the card stays visible
    /// and a load attempt reports the real typed error.
    pub fn slot_metas(&self) -> [Option<SlotMeta>; 4] {
        self.slot_summaries().map(|entry| entry.map(|summary| summary.meta))
    }

    /// Verify card metadata and loadability. Damaged or incompatible files yield
    /// `Some` with `loadable: false` so the card stays visible without
    /// highlighting Load.
    pub fn slot_summaries(&self) -> [Option<SlotSummary>; 4] {
        let live_rules = fn64_abi::memory_rules::active_simulation_rules_digest();
        StateSlot::ALL.map(|slot| {
            let verify_res = self
                .open_slot_read(slot)
                .and_then(|file| verify(self.archive, self.rom_sha256, file));
            match verify_res {
                Ok((meta, _)) => {
                    let loadable =
                        validate_slot_meta_policy(&meta, live_rules, &self.policy).is_ok()
                            && validate_extension_checkpoint_policy(
                                meta.extension_checkpoint.as_ref(),
                                self.policy.extension_digest,
                                true,
                            )
                            .is_ok();
                    Some(SlotSummary { meta, loadable })
                }
                Err(StateFileError::Empty) => None,
                Err(_) => {
                    let saved_at_unix_ms = self
                        .open_slot_read(slot)
                        .ok()
                        .and_then(|f| f.metadata().ok())
                        .and_then(|m| m.modified().ok())
                        .and_then(meta::system_time_to_unix_ms);
                    Some(SlotSummary {
                        meta: SlotMeta {
                            title: None,
                            note: None,
                            saved_at_unix_ms,
                            play_time_secs: None,
                            thumbnail: None,
                            memory_rules_digest: None,
                            memory_rules_fired_sequences: Vec::new(),
                            mod_profile: None,
                            extension_checkpoint: None,
                        },
                        loadable: false,
                    })
                }
            }
        })
    }

    pub fn read_meta(&self, slot: StateSlot) -> Result<SlotMeta, StateFileError> {
        let file = self.open_slot_read(slot)?;
        if let Some(codec) = self.archive {
            return codec.metadata(self.rom_sha256, &read_bounded(file)?);
        }
        meta::read_opened_file_meta(self.rom_sha256, file)
    }

    pub fn write(&self, slot: StateSlot, payload: &[u8]) -> Result<(), StateFileError> {
        if self.policy.extension_digest.is_some()
            || fn64_abi::extension::has_installed_extension()
        {
            return Err(StateFileError::ExtensionMetadataRequired);
        }
        if self.archive.is_some() {
            return self.write_with_meta(slot, &SlotMeta::default(), payload);
        }
        let file = encode_file(self.rom_sha256, payload);
        match &self.confined_rom_dir {
            Some(dir) => Ok(dir.write_atomically(&self.slot_file_name(slot), &file)?),
            None => Ok(write_atomically(&self.path(slot), &file)?),
        }
    }

    pub fn write_with_meta(
        &self,
        slot: StateSlot,
        meta: &SlotMeta,
        payload: &[u8],
    ) -> Result<(), StateFileError> {
        let file = if let Some(codec) = self.archive {
            let existing = match &self.confined_rom_dir {
                Some(dir) => dir.open_read(&self.slot_file_name(slot)),
                None => std::fs::File::open(self.path(slot)),
            };
            match existing {
                Ok(file) => {
                    codec.metadata(self.rom_sha256, &read_bounded(file)?)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            codec.encode(self.rom_sha256, meta, payload)?
        } else {
            encode_file_with_meta(self.rom_sha256, meta, payload)
        };
        match &self.confined_rom_dir {
            Some(dir) => Ok(dir.write_atomically(&self.slot_file_name(slot), &file)?),
            None => Ok(write_atomically(&self.path(slot), &file)?),
        }
    }

    pub fn read(&self, slot: StateSlot) -> Result<Vec<u8>, StateFileError> {
        let (meta, payload) = self.read_with_meta(slot)?;
        if meta.extension_checkpoint.is_some() {
            return Err(StateFileError::ExtensionMetadataRequired);
        }
        Ok(payload)
    }

    pub fn read_with_meta(&self, slot: StateSlot) -> Result<(SlotMeta, Vec<u8>), StateFileError> {
        let file = self.open_slot_read(slot)?;
        let bytes = read_bounded(file)?;
        if let Some(codec) = self.archive {
            return codec.decode(self.rom_sha256, &bytes);
        }
        decode_file_with_meta(self.rom_sha256, &bytes)
    }
}

/// Step the session to the next instant `blocker` allows.
fn settle(blocker: fn() -> Option<SaveBlocker>) -> Result<(), SaveStateError> {
    let limit = fn64_abi::sim_time() + MAX_SETTLE_CYCLES;
    loop {
        match blocker() {
            None => return Ok(()),
            Some(blocker @ SaveBlocker::Busy(_)) if fn64_abi::sim_time() < limit => {
                if !fn64_abi::run_one_step() {
                    let Some(deadline) = fn64_abi::next_device_deadline() else {
                        return Err(blocker.into());
                    };
                    fn64_abi::advance_virtual_time(deadline.max(fn64_abi::sim_time()));
                }
            }
            Some(blocker) => return Err(blocker.into()),
        }
    }
}

/// Capture this thread's session, stepping it first if it is mid-work.
/// Refuses if a WASM extension is armed; use [`capture_session_with_extension`].
pub fn capture_session() -> Result<Vec<u8>, SaveStateError> {
    settle(blocker)?;
    fn64_abi::save_state::capture()
}

/// Capture this thread's settled session along with its deterministic 340-byte
/// [`ExtensionCheckpoint`] when a WASM extension is armed.
pub fn capture_session_with_extension(
) -> Result<(Vec<u8>, Option<ExtensionCheckpoint>), SaveStateError> {
    settle(blocker)?;
    fn64_abi::save_state::capture_with_extension()
}

/// Step the session to an instant `state` can replace it at. A state that does
/// not fit is refused before the guest runs, and again if the host has changed
/// the session since.
fn settle_for_with_extension(
    state: &LoadableState,
    prepared_extension: Option<&PreparedExtensionRestore>,
) -> Result<(), SaveStateError> {
    check_extension_for_restore(prepared_extension)?;
    state.check()?;
    settle(load_blocker)?;
    check_extension_for_restore(prepared_extension)?;
    state.check()
}

fn check_extension_for_restore(
    prepared_extension: Option<&PreparedExtensionRestore>,
) -> Result<(), SaveStateError> {
    let armed = fn64_abi::extension::has_installed_extension();
    match (armed, prepared_extension) {
        (true, None) | (false, Some(_)) => Err(SaveStateError::Incompatible(
            "extension checkpoint presence does not match the live session",
        )),
        (true, Some(prep)) => fn64_abi::extension::validate_checkpoint_for_live(prep.checkpoint())
            .map_err(|_| {
                SaveStateError::Incompatible(
                    "extension checkpoint is incompatible with live extension or memory ranges",
                )
            }),
        (false, None) => Ok(()),
    }
}

/// Replace this thread's session. An error leaves it running where it was.
///
/// Settling runs the guest, which can still write the player's saves.
/// `before_apply` runs after that and right before the state replaces them, so
/// back them up there and nowhere earlier. Its error cancels the load. A state
/// this session can never take is refused before any of that.
pub fn restore_session<E: From<SaveStateError>>(
    state: LoadableState,
    before_apply: impl FnOnce(&LoadableState) -> Result<(), E>,
) -> Result<(), E> {
    restore_session_with_extension(state, None, before_apply)
}

/// Extension-aware session restore: verifies `prepared_extension` both before
/// and after settlement, runs `before_apply`, applies machine state, and
/// publishes `prepared_extension` infallibly after machine restore succeeds.
pub fn restore_session_with_extension<E: From<SaveStateError>>(
    state: LoadableState,
    prepared_extension: Option<PreparedExtensionRestore>,
    before_apply: impl FnOnce(&LoadableState) -> Result<(), E>,
) -> Result<(), E> {
    settle_for_with_extension(&state, prepared_extension.as_ref())?;
    before_apply(&state)?;
    Ok(state.restore_with_extension(prepared_extension)?)
}

#[cfg(test)]
mod census_tests;
#[cfg(test)]
mod tests;
