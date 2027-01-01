//! Pure-Rust bounded restricted ZIP container (`.fn64save`) reader, writer,
//! stream-preserving card editor, allowlisted exporter, and damage-matrix evaluator.
//!
//! Spec references:
//! - Save-Format Spec R4 §5.5 (container members, raw RGBA picture, no third-party ZIP crate,
//!   byte-for-byte stream copy for #1011 card edits, #1012 sharing allowlist)
//! - Save-Format Spec R4 §5.6 (newer-version refusal, read-only open)
//! - Save-Format Spec R3 §7.1–§7.4, §11.1–§11.3 (member classes, damage matrix, strict reader checks)
//!
//! Clean-room provenance: PKWARE APPNOTE sec. 4.3–4.5 (Stored=0, Deflate=8 via
//! `flate2` + `crc32fast`, SHA-256 via `sha2`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};

use crate::manifest::{
    Card, ExtensionCheckpointRef, GameIdentity, MachineDescriptor, Manifest, ManifestError,
    MediaDescriptor, MediaKind, OptionalDescriptor, Picture, SaveKind, SessionPolicy,
    CONTAINER_FORMAT, CONTROLLER_PAK_BANK_BYTES, EXTENSION_CHECKPOINT_BYTES, MAX_CARD_BYTES,
    MAX_MANIFEST_BYTES, MIMETYPE, PICTURE_RGBA_BYTES,
};
use crate::migrate::{decode_any_machine, upgrade_to_current, MachineDecodeError};
use crate::v26;
use crate::MACHINE_FORMAT;

const ZIP_LFH_SIG: u32 = 0x0403_4B50;
const ZIP_CDH_SIG: u32 = 0x0201_4B50;
const ZIP_EOCD_SIG: u32 = 0x0605_4B50;

const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;

/// Maximum `.fn64save` archive file size accepted by the reader (32 MiB).
pub const MAX_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of ZIP entries parsed in one archive.
pub const MAX_ZIP_ENTRIES: usize = 32;
/// Maximum uncompressed `machine.bin` size (32 MiB; real F26 is ~8.5 MiB).
pub const MAX_MACHINE_UNCOMPRESSED_BYTES: usize = v26::MAX_MACHINE_PAYLOAD_BYTES;
/// Maximum uncompressed size of any single media file (16-bank pak = 512 KiB).
pub const MAX_MEDIA_UNCOMPRESSED_BYTES: usize = 16 * CONTROLLER_PAK_BANK_BYTES;
/// Maximum sum of uncompressed bytes across all members in one archive (40 MiB).
pub const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 40 * 1024 * 1024;

/// Errors returned when building or rewriting `.fn64save` archives.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContainerError {
    #[error("manifest error: {0}")]
    Manifest(#[from] ManifestError),
    #[error("machine validation failed: {0}")]
    Validation(#[from] v26::ValidationError),
    #[error("container error: {0}")]
    InvalidArchive(String),
    #[error("cannot edit card on an archive that is not structurally intact: {0}")]
    CannotRewrite(String),
    #[error("export refused: {0}")]
    ExportRefused(String),
    #[error("I/O error: {0}")]
    Io(String),
}

impl From<io::Error> for ContainerError {
    fn from(value: io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

/// One in-game save medium (cartridge chip or Controller Pak) in raw device byte order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaItem {
    pub kind: MediaKind,
    /// Controller port 1..=4 for `ControllerPak`, `None` for cartridge chips.
    pub port: Option<u8>,
    /// Bank count (1|2|4|8|16) for `ControllerPak`, `None` for cartridge chips.
    pub banks: Option<u8>,
    /// Active bank (`0..banks`) for `ControllerPak`, `None` for cartridge chips.
    pub active_bank: Option<u8>,
    pub bytes: Vec<u8>,
}

impl MediaItem {
    pub fn cartridge(kind: MediaKind, bytes: Vec<u8>) -> Result<Self, ContainerError> {
        let Some(expected) = kind.expected_cart_size() else {
            return Err(ContainerError::InvalidArchive(
                "MediaItem::cartridge requires a cartridge chip kind".into(),
            ));
        };
        if bytes.len() as u64 != expected {
            return Err(ContainerError::InvalidArchive(format!(
                "cartridge media size {} != expected {}",
                bytes.len(),
                expected
            )));
        }
        Ok(Self {
            kind,
            port: None,
            banks: None,
            active_bank: None,
            bytes,
        })
    }

    pub fn controller_pak(
        port: u8,
        banks: u8,
        active_bank: u8,
        bytes: Vec<u8>,
    ) -> Result<Self, ContainerError> {
        if !(1..=4).contains(&port) {
            return Err(ContainerError::InvalidArchive(
                "controller pak port must be 1..=4".into(),
            ));
        }
        if !matches!(banks, 1 | 2 | 4 | 8 | 16) || active_bank >= banks {
            return Err(ContainerError::InvalidArchive(
                "invalid controller pak bank_count or active_bank".into(),
            ));
        }
        let expected = usize::from(banks) * CONTROLLER_PAK_BANK_BYTES;
        if bytes.len() != expected {
            return Err(ContainerError::InvalidArchive(format!(
                "controller pak size {} != expected {}",
                bytes.len(),
                expected
            )));
        }
        Ok(Self {
            kind: MediaKind::ControllerPak,
            port: Some(port),
            banks: Some(banks),
            active_bank: Some(active_bank),
            bytes,
        })
    }

    pub fn canonical_name(&self) -> String {
        match self.kind.expected_cart_name() {
            Some(name) => name.to_owned(),
            None => format!("media/pak{}.mpk", self.port.unwrap_or(1)),
        }
    }

    pub fn descriptor(&self) -> MediaDescriptor {
        MediaDescriptor {
            name: self.canonical_name(),
            kind: self.kind,
            port: self.port,
            banks: self.banks,
            active_bank: self.active_bank,
            size: self.bytes.len() as u64,
            sha256: sha256_hex(&self.bytes),
        }
    }
}

/// Complete input to build a state or media-only `.fn64save` archive.
#[derive(Clone, Debug)]
pub struct SaveArchiveBuilder {
    pub save_id: String,
    pub revision: u64,
    pub game_sha256: String,
    pub media: Vec<MediaItem>,
    pub machine: Option<v26::Machine>,
    pub session: Option<SessionPolicy>,
    pub extension_bin: Option<Vec<u8>>,
    pub card: Option<Card>,
    pub picture: Option<Picture>,
}

/// Outcome of reading an optional member (`card.json` or `picture.rgba`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptionalOutcome<T> {
    Present(T),
    Absent,
    /// Optional member was missing despite manifest entry, corrupt, or over limit.
    /// Per R3 §11.1, only this member gets a placeholder; state load still succeeds.
    Damaged(String),
}

/// Verified medium recovered from an archive (intact OR damaged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredMedium {
    pub descriptor: MediaDescriptor,
    pub bytes: Vec<u8>,
}

/// Classification matching every row of R3 §11.1's damage matrix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveStatus {
    /// Intact state archive that can be listed, loaded, and has all media verified.
    ReadyState,
    /// Intact media-only archive (no machine payload).
    ReadyMediaOnly,
    /// Unknown newer `container` version: refused for load AND media recovery.
    NeedsNewerContainer { found_container: u32 },
    /// Newer `machine.format`: state refused, but card, picture, and verified media work!
    NeedsNewerMachine { found_format: u32 },
    /// Game identity mismatch (`game.sha256` differs): not damage; media recoverable by choice.
    DifferentGame {
        expected_sha256: String,
        found_sha256: String,
    },
    /// Machine decoded cleanly but failed wire validation (`"Not a valid save"`).
    InvalidMachine(String),
    /// Archive, fixed member, extra member, machine hash, or medium hash is damaged.
    Damaged(String),
}

/// Full result of inspecting a `.fn64save` archive (serving listing, import, recovery, and load).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveInspection {
    pub status: ArchiveStatus,
    pub manifest: Option<Manifest>,
    pub card: OptionalOutcome<Card>,
    pub picture: OptionalOutcome<Picture>,
    /// Individually verified media recovered from the archive (non-empty even on
    /// torn machine tails, newer machine formats, extra members, or single-medium corruption).
    pub recovered_media: Vec<RecoveredMedium>,
    /// Names of declared media that failed CRC/SHA-256/size verification (kept in file, not imported).
    pub failed_media: Vec<String>,
    /// Decoded, validated, and migrated current-format machine (only when `status == ReadyState`).
    pub machine: Option<Box<v26::Machine>>,
    /// Verified 340-byte `extension.bin` when declared in `manifest.session` and intact.
    pub extension_bin: Option<Vec<u8>>,
}

impl ArchiveInspection {
    pub fn can_load_state(&self) -> bool {
        matches!(self.status, ArchiveStatus::ReadyState) && self.machine.is_some()
    }

    pub fn user_message(&self) -> &'static str {
        match &self.status {
            ArchiveStatus::ReadyState => "Ready to load.",
            ArchiveStatus::ReadyMediaOnly => "In-game save archive.",
            ArchiveStatus::NeedsNewerContainer { .. }
            | ArchiveStatus::NeedsNewerMachine { .. } => {
                "Made with a newer fn64. Update fn64 to load it."
            }
            ArchiveStatus::DifferentGame { .. } => "Different game or version.",
            ArchiveStatus::InvalidMachine(_) => "Not a valid save.",
            ArchiveStatus::Damaged(_) => "Damaged save file.",
        }
    }
}

/// Allowlist switches for sanitized export (Spec R3 §11.3, #1012).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SanitizedExportOptions {
    pub new_save_id: String,
    pub include_title: bool,
    pub include_note: bool,
    pub include_saved_at: bool,
    pub include_play_time: bool,
    pub include_picture: bool,
    pub include_machine: bool,
    /// When `Some`, export only the named media (only allowed for media-only exports;
    /// state exports must carry their full media set so the file stays coherent).
    pub selected_media: Option<BTreeSet<String>>,
}

/// Compute lowercase hexadecimal SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Build a canonical, self-verified `.fn64save` archive in memory.
/// Refuses to produce any archive that its own reader would reject (R3 §7.4).
pub fn write_archive(builder: &SaveArchiveBuilder) -> Result<Vec<u8>, ContainerError> {
    let mut media_sorted = builder.media.clone();
    media_sorted.sort_by_key(MediaItem::canonical_name);

    let (kind, machine_bytes, machine_desc) = match &builder.machine {
        Some(machine) => {
            machine.validate()?;
            let raw = machine.encode_payload();
            if raw.len() > MAX_MACHINE_UNCOMPRESSED_BYTES {
                return Err(ContainerError::InvalidArchive(format!(
                    "encoded machine.bin size {} exceeds cap {MAX_MACHINE_UNCOMPRESSED_BYTES}",
                    raw.len()
                )));
            }
            let desc = MachineDescriptor {
                format: MACHINE_FORMAT,
                size: raw.len() as u64,
                sha256: sha256_hex(&raw),
            };
            (SaveKind::State, Some(raw), Some(desc))
        }
        None => (SaveKind::MediaOnly, None, None),
    };

    let mut session = builder.session.clone();
    if let Some(ext_bytes) = &builder.extension_bin {
        if ext_bytes.len() != EXTENSION_CHECKPOINT_BYTES {
            return Err(ContainerError::InvalidArchive(
                "extension.bin must be exactly 340 bytes".into(),
            ));
        }
        let s = session.get_or_insert_with(SessionPolicy::default);
        s.extension_checkpoint = Some(ExtensionCheckpointRef {
            size: ext_bytes.len() as u64,
            sha256: sha256_hex(ext_bytes),
        });
    } else if session
        .as_ref()
        .and_then(|s| s.extension_checkpoint.as_ref())
        .is_some()
    {
        return Err(ContainerError::InvalidArchive(
            "session declares extension_checkpoint without extension.bin bytes".into(),
        ));
    }

    let mut optional_descs = Vec::new();
    let card_bytes = match &builder.card {
        Some(card) => {
            let bytes = card.to_json_bytes()?;
            optional_descs.push(OptionalDescriptor {
                name: "card.json".into(),
                size: bytes.len() as u64,
                sha256: sha256_hex(&bytes),
            });
            Some(bytes)
        }
        None => None,
    };
    let picture_bytes = match &builder.picture {
        Some(pic) => {
            let bytes = pic.as_bytes();
            optional_descs.push(OptionalDescriptor {
                name: "picture.rgba".into(),
                size: bytes.len() as u64,
                sha256: sha256_hex(bytes),
            });
            Some(bytes.to_vec())
        }
        None => None,
    };

    let manifest = Manifest {
        container: CONTAINER_FORMAT,
        kind,
        save_id: builder.save_id.clone(),
        revision: builder.revision,
        game: GameIdentity {
            sha256: builder.game_sha256.clone(),
        },
        media: media_sorted.iter().map(MediaItem::descriptor).collect(),
        machine: machine_desc,
        session,
        optional: optional_descs,
    };
    manifest.validate()?;
    if let Some(machine) = &builder.machine {
        manifest.validate_matches_machine(machine)?;
    }

    let manifest_bytes = manifest.to_json_bytes()?;

    // Assemble ZIP entries in canonical order:
    // 1. mimetype (Stored, first)
    // 2. manifest.json (Deflate)
    // 3. media/* (Deflate) -- BEFORE machine.bin so a torn machine tail leaves media intact!
    // 4. extension.bin (if present, Stored)
    // 5. card.json (if present, Deflate)
    // 6. picture.rgba (if present, Deflate)
    // 7. machine.bin (if present, Deflate)
    let mut entries = Vec::<RawZipMember>::new();
    entries.push(RawZipMember::from_uncompressed(
        "mimetype",
        MIMETYPE.as_bytes(),
        ZIP_METHOD_STORED,
    )?);
    entries.push(RawZipMember::from_uncompressed(
        "manifest.json",
        &manifest_bytes,
        ZIP_METHOD_DEFLATE,
    )?);
    for m in &media_sorted {
        entries.push(RawZipMember::from_uncompressed(
            &m.canonical_name(),
            &m.bytes,
            ZIP_METHOD_DEFLATE,
        )?);
    }
    if let Some(ext) = &builder.extension_bin {
        entries.push(RawZipMember::from_uncompressed(
            "extension.bin",
            ext,
            ZIP_METHOD_STORED,
        )?);
    }
    if let Some(cb) = &card_bytes {
        entries.push(RawZipMember::from_uncompressed(
            "card.json",
            cb,
            ZIP_METHOD_DEFLATE,
        )?);
    }
    if let Some(pb) = &picture_bytes {
        entries.push(RawZipMember::from_uncompressed(
            "picture.rgba",
            pb,
            ZIP_METHOD_DEFLATE,
        )?);
    }
    if let Some(mb) = &machine_bytes {
        entries.push(RawZipMember::from_uncompressed(
            "machine.bin",
            mb,
            ZIP_METHOD_DEFLATE,
        )?);
    }

    let archive = encode_zip_members(&entries)?;
    if archive.len() > MAX_ARCHIVE_BYTES {
        return Err(ContainerError::InvalidArchive(format!(
            "encoded archive size {} exceeds cap {MAX_ARCHIVE_BYTES}",
            archive.len()
        )));
    }
    Ok(archive)
}

/// Inspect a `.fn64save` file on disk read-only (never modifies the file).
/// If `expected_game_sha256` is `Some`, a differing `game.sha256` produces
/// `ArchiveStatus::DifferentGame` while still returning verified media.
pub fn inspect_path_readonly(
    path: &Path,
    expected_game_sha256: Option<&str>,
) -> Result<ArchiveInspection, ContainerError> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_ARCHIVE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Ok(ArchiveInspection {
            status: ArchiveStatus::Damaged(format!(
                "archive exceeds {} byte cap",
                MAX_ARCHIVE_BYTES
            )),
            manifest: None,
            card: OptionalOutcome::Absent,
            picture: OptionalOutcome::Absent,
            recovered_media: Vec::new(),
            failed_media: Vec::new(),
            machine: None,
            extension_bin: None,
        });
    }
    Ok(inspect_archive(&bytes, expected_game_sha256))
}

/// Inspect raw `.fn64save` archive bytes and evaluate the full R3 §11.1 damage matrix.
pub fn inspect_archive(bytes: &[u8], expected_game_sha256: Option<&str>) -> ArchiveInspection {
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return damaged_empty(format!("archive exceeds {} byte cap", MAX_ARCHIVE_BYTES));
    }

    match parse_strict_zip(bytes) {
        Ok(zip) => inspect_parsed_zip(bytes, &zip, expected_game_sha256, None),
        Err(zip_err) => {
            // Structural ZIP damage (e.g., torn machine.bin tail destroying EOCD/CD).
            // Per R3 §11.1: recover ONLY media that are uniquely bounded and individually
            // verified against a readable, known container-1 manifest.
            recover_from_torn_zip(bytes, zip_err)
        }
    }
}

/// Rewrite `card.json` (e.g. title/note edit for #1011) into a new verified archive,
/// copying `machine.bin`, `media/*`, `extension.bin`, and `picture.rgba` compressed
/// streams **byte-for-byte** without decompressing or recompressing `machine.bin` (R4 §5.5).
pub fn rewrite_card_preserving_streams(
    archive_bytes: &[u8],
    new_card: Option<&Card>,
) -> Result<Vec<u8>, ContainerError> {
    let zip = parse_strict_zip(archive_bytes)
        .map_err(|e| ContainerError::CannotRewrite(e))?;

    // Must have valid mimetype + manifest.json of container 1.
    let mime_entry = zip
        .entries
        .first()
        .ok_or_else(|| ContainerError::CannotRewrite("empty archive".into()))?;
    if mime_entry.name != "mimetype" || mime_entry.method != ZIP_METHOD_STORED {
        return Err(ContainerError::CannotRewrite(
            "first member must be stored mimetype".into(),
        ));
    }
    let mime_bytes = extract_member_bytes(archive_bytes, mime_entry, MIMETYPE.len())
        .map_err(ContainerError::CannotRewrite)?;
    if mime_bytes != MIMETYPE.as_bytes() {
        return Err(ContainerError::CannotRewrite("invalid mimetype".into()));
    }

    let manifest_entry = zip
        .by_name("manifest.json")
        .ok_or_else(|| ContainerError::CannotRewrite("missing manifest.json".into()))?;
    let manifest_raw = extract_member_bytes(archive_bytes, manifest_entry, MAX_MANIFEST_BYTES)
        .map_err(ContainerError::CannotRewrite)?;
    let manifest = Manifest::parse_json(&manifest_raw)?;

    // Reject extra members before rewriting.
    let allowed = allowed_member_names(&manifest);
    for entry in &zip.entries {
        if !allowed.contains(entry.name.as_str()) {
            return Err(ContainerError::CannotRewrite(format!(
                "archive contains unexpected extra member '{}'",
                entry.name
            )));
        }
    }

    // Encode new card.json (refuses > 64 KiB, never truncates).
    let new_card_bytes = match new_card {
        Some(card) => Some(card.to_json_bytes()?),
        None => None,
    };

    let new_revision = manifest.revision.checked_add(1).ok_or_else(|| {
        ContainerError::CannotRewrite("manifest revision counter exhausted".into())
    })?;

    // Mutate only `revision` and the `card.json` entry of `optional` on the raw
    // JSON Value so unknown forward-compatibility keys in `manifest.json` survive
    // card edits untouched (#1011).
    let mut raw_manifest: serde_json::Value = serde_json::from_slice(&manifest_raw)
        .map_err(|e| ContainerError::CannotRewrite(format!("manifest json error: {e}")))?;
    let root_obj = raw_manifest.as_object_mut().ok_or_else(|| {
        ContainerError::CannotRewrite("manifest root must be a JSON object".into())
    })?;
    root_obj.insert("revision".into(), serde_json::Value::from(new_revision));

    let mut optional_arr: Vec<serde_json::Value> = match root_obj.remove("optional") {
        Some(serde_json::Value::Array(items)) => items
            .into_iter()
            .filter(|v| v.get("name").and_then(|n| n.as_str()) != Some("card.json"))
            .collect(),
        Some(_) => {
            return Err(ContainerError::CannotRewrite(
                "manifest optional field must be an array".into(),
            ));
        }
        None => Vec::new(),
    };
    if let Some(cb) = &new_card_bytes {
        let card_entry = serde_json::to_value(OptionalDescriptor {
            name: "card.json".into(),
            size: cb.len() as u64,
            sha256: sha256_hex(cb),
        })
        .map_err(|e| ContainerError::CannotRewrite(format!("card descriptor encode error: {e}")))?;
        optional_arr.push(card_entry);
        optional_arr.sort_by(|a, b| {
            let na = a.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let nb = b.get("name").and_then(|n| n.as_str()).unwrap_or("");
            na.cmp(nb)
        });
    }
    if !optional_arr.is_empty() {
        root_obj.insert("optional".into(), serde_json::Value::Array(optional_arr));
    }

    let new_manifest_bytes = serde_json::to_vec_pretty(&raw_manifest)
        .map_err(|e| ContainerError::CannotRewrite(format!("manifest serialize error: {e}")))?;
    if new_manifest_bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::SizeExceedsLimit {
            len: new_manifest_bytes.len(),
            limit: MAX_MANIFEST_BYTES,
        }
        .into());
    }
    // Re-verify rewritten manifest against strict parser before emitting archive.
    let _ = Manifest::parse_json(&new_manifest_bytes)?;

    // Rebuild ZIP copying raw compressed slices byte-for-byte for every non-manifest, non-card member.
    let mut out_members = Vec::<RawZipMember>::new();
    out_members.push(RawZipMember::from_uncompressed(
        "mimetype",
        MIMETYPE.as_bytes(),
        ZIP_METHOD_STORED,
    )?);
    out_members.push(RawZipMember::from_uncompressed(
        "manifest.json",
        &new_manifest_bytes,
        ZIP_METHOD_DEFLATE,
    )?);

    // Preserve media/*, extension.bin, picture.rgba, machine.bin raw streams untouched!
    let copy_raw = |entry: &ZipEntry| -> RawZipMember {
        RawZipMember {
            name: entry.name.clone(),
            method: entry.method,
            crc32: entry.crc32,
            uncompressed_size: entry.uncompressed_size,
            compressed_data: archive_bytes[entry.data_start..entry.data_end].to_vec(),
        }
    };

    for entry in &zip.entries {
        if entry.name.starts_with("media/") {
            out_members.push(copy_raw(entry));
        }
    }
    if let Some(ext) = zip.by_name("extension.bin") {
        out_members.push(copy_raw(ext));
    }
    if let Some(cb) = &new_card_bytes {
        out_members.push(RawZipMember::from_uncompressed(
            "card.json",
            cb,
            ZIP_METHOD_DEFLATE,
        )?);
    }
    if let Some(pic) = zip.by_name("picture.rgba") {
        out_members.push(copy_raw(pic));
    }
    if let Some(mach) = zip.by_name("machine.bin") {
        out_members.push(copy_raw(mach));
    }

    encode_zip_members(&out_members)
}

/// Build a sanitized export archive strictly from an allowlist (Spec R3 §11.3, #1012).
/// Unknown JSON keys, extra members, and non-selected card fields are never copied.
pub fn sanitized_export(
    source_bytes: &[u8],
    options: &SanitizedExportOptions,
) -> Result<Vec<u8>, ContainerError> {
    if !crate::manifest::is_valid_save_id(&options.new_save_id) {
        return Err(ContainerError::ExportRefused(
            "new_save_id must be a valid portable identifier".into(),
        ));
    }
    let inspected = inspect_archive(source_bytes, None);
    let Some(manifest) = inspected.manifest else {
        return Err(ContainerError::ExportRefused(
            "source archive has no readable container-1 manifest".into(),
        ));
    };

    if options.include_machine {
        if inspected.status != ArchiveStatus::ReadyState {
            return Err(ContainerError::ExportRefused(
                "cannot export machine state from a non-loadable archive".into(),
            ));
        }
        if options.selected_media.is_some() {
            return Err(ContainerError::ExportRefused(
                "cannot omit media from a state export without changing machine meaning".into(),
            ));
        }
    }

    let chosen_media: Vec<MediaItem> = inspected
        .recovered_media
        .into_iter()
        .filter(|m| {
            options
                .selected_media
                .as_ref()
                .map_or(true, |sel| sel.contains(&m.descriptor.name))
        })
        .map(|m| MediaItem {
            kind: m.descriptor.kind,
            port: m.descriptor.port,
            banks: m.descriptor.banks,
            active_bank: m.descriptor.active_bank,
            bytes: m.bytes,
        })
        .collect();

    if !options.include_machine && chosen_media.is_empty() {
        return Err(ContainerError::ExportRefused(
            "media-only export must include at least one verified medium".into(),
        ));
    }

    let exported_card = match inspected.card {
        OptionalOutcome::Present(src) => {
            let filtered = Card {
                title: if options.include_title { src.title } else { None },
                note: if options.include_note { src.note } else { None },
                saved_at_ms: if options.include_saved_at {
                    src.saved_at_ms
                } else {
                    None
                },
                play_time_s: if options.include_play_time {
                    src.play_time_s
                } else {
                    None
                },
                request_instant: None,
                capture_instant: None,
                overshoot_delta: None,
            };
            if filtered == Card::default() {
                None
            } else {
                Some(filtered)
            }
        }
        OptionalOutcome::Absent | OptionalOutcome::Damaged(_) => None,
    };

    let exported_picture = if options.include_picture {
        match inspected.picture {
            OptionalOutcome::Present(pic) => {
                // Force opaque alpha channel on exported RGBA pixels (R3 §11.3).
                let mut raw = pic.into_bytes();
                for px in raw.chunks_exact_mut(4) {
                    px[3] = 0xFF;
                }
                Some(Picture::try_new(raw)?)
            }
            OptionalOutcome::Absent | OptionalOutcome::Damaged(_) => None,
        }
    } else {
        None
    };

    let builder = SaveArchiveBuilder {
        save_id: options.new_save_id.clone(),
        revision: 1,
        game_sha256: manifest.game.sha256,
        media: chosen_media,
        machine: if options.include_machine {
            inspected.machine.map(|m| *m)
        } else {
            None
        },
        session: if options.include_machine {
            manifest.session
        } else {
            None
        },
        extension_bin: if options.include_machine {
            inspected.extension_bin
        } else {
            None
        },
        card: exported_card,
        picture: exported_picture,
    };

    write_archive(&builder)
}

/// Inspect raw compressed slice of a named member (for stream-preservation verification).
pub fn raw_compressed_member_slice<'a>(
    archive_bytes: &'a [u8],
    member_name: &str,
) -> Option<&'a [u8]> {
    let zip = parse_strict_zip(archive_bytes).ok()?;
    let entry = zip.by_name(member_name)?;
    Some(&archive_bytes[entry.data_start..entry.data_end])
}

// ---------------------------------------------------------------------------
// Internal inspection & damage-matrix logic
// ---------------------------------------------------------------------------

fn damaged_empty(reason: String) -> ArchiveInspection {
    ArchiveInspection {
        status: ArchiveStatus::Damaged(reason),
        manifest: None,
        card: OptionalOutcome::Absent,
        picture: OptionalOutcome::Absent,
        recovered_media: Vec::new(),
        failed_media: Vec::new(),
        machine: None,
        extension_bin: None,
    }
}

fn allowed_member_names(manifest: &Manifest) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    set.insert("mimetype".to_owned());
    set.insert("manifest.json".to_owned());
    if manifest.machine.is_some() {
        set.insert("machine.bin".to_owned());
    }
    if manifest
        .session
        .as_ref()
        .and_then(|s| s.extension_checkpoint.as_ref())
        .is_some()
    {
        set.insert("extension.bin".to_owned());
    }
    for m in &manifest.media {
        set.insert(m.name.clone());
    }
    for o in &manifest.optional {
        set.insert(o.name.clone());
    }
    set
}

fn inspect_parsed_zip(
    bytes: &[u8],
    zip: &ParsedZip,
    expected_game_sha256: Option<&str>,
    structural_error: Option<String>,
) -> ArchiveInspection {
    // 1. Check fixed member `mimetype` (must be first, stored, exact content).
    let mimetype_ok = zip
        .entries
        .first()
        .filter(|e| e.name == "mimetype" && e.method == ZIP_METHOD_STORED)
        .and_then(|e| extract_member_bytes(bytes, e, MIMETYPE.len()).ok())
        .is_some_and(|raw| raw == MIMETYPE.as_bytes());

    // 2. Check fixed member `manifest.json`.
    let Some(manifest_entry) = zip.by_name("manifest.json") else {
        return damaged_empty("missing fixed member manifest.json".into());
    };
    let manifest_raw = match extract_member_bytes(bytes, manifest_entry, MAX_MANIFEST_BYTES) {
        Ok(raw) => raw,
        Err(err) => return damaged_empty(format!("unreadable manifest.json: {err}")),
    };
    let manifest = match Manifest::parse_json(&manifest_raw) {
        Ok(m) => m,
        Err(ManifestError::UnsupportedContainer { found, .. }) => {
            // R3 §11.1: Unknown container -> NeedsNewerContainer, NO load, NO media recovery.
            return ArchiveInspection {
                status: ArchiveStatus::NeedsNewerContainer {
                    found_container: found,
                },
                manifest: None,
                card: OptionalOutcome::Absent,
                picture: OptionalOutcome::Absent,
                recovered_media: Vec::new(),
                failed_media: Vec::new(),
                machine: None,
                extension_bin: None,
            };
        }
        Err(err) => return damaged_empty(format!("invalid manifest.json: {err}")),
    };

    // 3. Recover optional members (`card.json`, `picture.rgba`) independently.
    let card = inspect_optional_card(bytes, zip, &manifest);
    let picture = inspect_optional_picture(bytes, zip, &manifest);

    // 4. Individually verify every declared medium against size, CRC-32, and manifest SHA-256.
    let mut recovered_media = Vec::new();
    let mut failed_media = Vec::new();
    for desc in &manifest.media {
        let verified = zip.by_name(&desc.name).and_then(|entry| {
            let cap = (desc.size as usize).min(MAX_MEDIA_UNCOMPRESSED_BYTES);
            let raw = extract_member_bytes(bytes, entry, cap).ok()?;
            if raw.len() as u64 == desc.size && sha256_hex(&raw) == desc.sha256 {
                Some(raw)
            } else {
                None
            }
        });
        match verified {
            Some(raw) => recovered_media.push(RecoveredMedium {
                descriptor: desc.clone(),
                bytes: raw,
            }),
            None => failed_media.push(desc.name.clone()),
        }
    }

    // Check structural / fixed member / extra member errors first (media still recovered!).
    if let Some(err) = structural_error {
        return ArchiveInspection {
            status: ArchiveStatus::Damaged(err),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin: None,
        };
    }
    if !mimetype_ok {
        return ArchiveInspection {
            status: ArchiveStatus::Damaged(
                "fixed member 'mimetype' is missing, compressed, not first, or has wrong content"
                    .into(),
            ),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin: None,
        };
    }

    let allowed = allowed_member_names(&manifest);
    if let Some(extra) = zip
        .entries
        .iter()
        .find(|e| !allowed.contains(e.name.as_str()))
    {
        return ArchiveInspection {
            status: ArchiveStatus::Damaged(format!(
                "archive contains undeclared extra member '{}'",
                extra.name
            )),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin: None,
        };
    }

    // Check game identity mismatch (R3 §11.1: wrong input, not damage; media still recoverable).
    if let Some(expected) = expected_game_sha256 {
        if manifest.game.sha256 != expected {
            return ArchiveInspection {
                status: ArchiveStatus::DifferentGame {
                    expected_sha256: expected.to_owned(),
                    found_sha256: manifest.game.sha256.clone(),
                },
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin: None,
            };
        }
    }

    // Handle media-only archives.
    if manifest.kind == SaveKind::MediaOnly {
        if !failed_media.is_empty() || recovered_media.is_empty() {
            return ArchiveInspection {
                status: ArchiveStatus::Damaged(format!(
                    "media-only archive has damaged or missing media: {}",
                    failed_media.join(", ")
                )),
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin: None,
            };
        }
        return ArchiveInspection {
            status: ArchiveStatus::ReadyMediaOnly,
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin: None,
        };
    }

    // State archive: check newer machine format BEFORE checking media failure so a newer
    // build's save reports `NeedsNewerMachine` cleanly while still offering recovered media.
    let Some(machine_desc) = manifest.machine.as_ref() else {
        return ArchiveInspection {
            status: ArchiveStatus::Damaged("state manifest lacks machine descriptor".into()),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin: None,
        };
    };
    if machine_desc.format > MACHINE_FORMAT {
        return ArchiveInspection {
            status: ArchiveStatus::NeedsNewerMachine {
                found_format: machine_desc.format,
            },
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin: None,
        };
    }

    // If any medium failed hash/CRC, state cannot load, but remaining verified media survive.
    if !failed_media.is_empty() {
        return ArchiveInspection {
            status: ArchiveStatus::Damaged(format!(
                "one or more media members failed verification: {}",
                failed_media.join(", ")
            )),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin: None,
        };
    }

    // Verify extension.bin if declared in manifest.session (R4 §5.3).
    let extension_bin = if let Some(ext_ref) = manifest
        .session
        .as_ref()
        .and_then(|s| s.extension_checkpoint.as_ref())
    {
        let Some(ext_entry) = zip.by_name("extension.bin") else {
            return ArchiveInspection {
                status: ArchiveStatus::Damaged(
                    "manifest.session names extension_checkpoint but extension.bin is missing"
                        .into(),
                ),
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin: None,
            };
        };
        let Ok(raw) = extract_member_bytes(bytes, ext_entry, EXTENSION_CHECKPOINT_BYTES) else {
            return ArchiveInspection {
                status: ArchiveStatus::Damaged("extension.bin is corrupt".into()),
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin: None,
            };
        };
        if raw.len() as u64 != ext_ref.size || sha256_hex(&raw) != ext_ref.sha256 {
            return ArchiveInspection {
                status: ArchiveStatus::Damaged("extension.bin size or SHA-256 mismatch".into()),
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin: None,
            };
        }
        Some(raw)
    } else {
        None
    };

    // Extract, verify SHA-256, decode, validate, and migrate `machine.bin`.
    let Some(machine_entry) = zip.by_name("machine.bin") else {
        return ArchiveInspection {
            status: ArchiveStatus::Damaged("missing machine.bin".into()),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin,
        };
    };
    let cap = (machine_desc.size as usize).min(MAX_MACHINE_UNCOMPRESSED_BYTES);
    let machine_raw = match extract_member_bytes(bytes, machine_entry, cap) {
        Ok(raw) => raw,
        Err(err) => {
            return ArchiveInspection {
                status: ArchiveStatus::Damaged(format!("machine.bin unreadable: {err}")),
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin,
            };
        }
    };
    if machine_raw.len() as u64 != machine_desc.size || sha256_hex(&machine_raw) != machine_desc.sha256 {
        return ArchiveInspection {
            status: ArchiveStatus::Damaged("machine.bin size or SHA-256 mismatch".into()),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin,
        };
    }

    let any_machine = match decode_any_machine(&machine_raw) {
        Ok(any) => any,
        Err(MachineDecodeError::NewerFormat { found, .. }) => {
            return ArchiveInspection {
                status: ArchiveStatus::NeedsNewerMachine {
                    found_format: found,
                },
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin,
            };
        }
        Err(MachineDecodeError::Validation(err)) => {
            return ArchiveInspection {
                status: ArchiveStatus::InvalidMachine(err.to_string()),
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin,
            };
        }
        Err(err) => {
            return ArchiveInspection {
                status: ArchiveStatus::Damaged(format!("machine.bin decode failed: {err}")),
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin,
            };
        }
    };

    if any_machine.format_version() != machine_desc.format {
        return ArchiveInspection {
            status: ArchiveStatus::Damaged(format!(
                "manifest machine.format ({}) disagrees with machine.bin header ({})",
                machine_desc.format,
                any_machine.format_version()
            )),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin,
        };
    }

    let machine = match upgrade_to_current(any_machine) {
        Ok(m) => m,
        Err(err) => {
            return ArchiveInspection {
                status: ArchiveStatus::InvalidMachine(err.to_string()),
                manifest: Some(manifest),
                card,
                picture,
                recovered_media,
                failed_media,
                machine: None,
                extension_bin,
            };
        }
    };

    if let Err(err) = manifest.validate_matches_machine(&machine) {
        return ArchiveInspection {
            status: ArchiveStatus::InvalidMachine(err.to_string()),
            manifest: Some(manifest),
            card,
            picture,
            recovered_media,
            failed_media,
            machine: None,
            extension_bin,
        };
    }

    ArchiveInspection {
        status: ArchiveStatus::ReadyState,
        manifest: Some(manifest),
        card,
        picture,
        recovered_media,
        failed_media,
        machine: Some(Box::new(machine)),
        extension_bin,
    }
}

fn inspect_optional_card(
    bytes: &[u8],
    zip: &ParsedZip,
    manifest: &Manifest,
) -> OptionalOutcome<Card> {
    let Some(desc) = manifest.optional.iter().find(|o| o.name == "card.json") else {
        return OptionalOutcome::Absent;
    };
    let Some(entry) = zip.by_name("card.json") else {
        return OptionalOutcome::Damaged("card.json declared in manifest but missing".into());
    };
    let raw = match extract_member_bytes(bytes, entry, MAX_CARD_BYTES) {
        Ok(raw) => raw,
        Err(err) => return OptionalOutcome::Damaged(format!("card.json unreadable: {err}")),
    };
    if raw.len() as u64 != desc.size || sha256_hex(&raw) != desc.sha256 {
        return OptionalOutcome::Damaged("card.json size or SHA-256 mismatch".into());
    }
    match Card::parse_json(&raw) {
        Ok(card) => OptionalOutcome::Present(card),
        Err(err) => OptionalOutcome::Damaged(format!("card.json invalid: {err}")),
    }
}

fn inspect_optional_picture(
    bytes: &[u8],
    zip: &ParsedZip,
    manifest: &Manifest,
) -> OptionalOutcome<Picture> {
    let Some(desc) = manifest.optional.iter().find(|o| o.name == "picture.rgba") else {
        return OptionalOutcome::Absent;
    };
    let Some(entry) = zip.by_name("picture.rgba") else {
        return OptionalOutcome::Damaged("picture.rgba declared in manifest but missing".into());
    };
    let raw = match extract_member_bytes(bytes, entry, PICTURE_RGBA_BYTES) {
        Ok(raw) => raw,
        Err(err) => return OptionalOutcome::Damaged(format!("picture.rgba unreadable: {err}")),
    };
    if raw.len() as u64 != desc.size || sha256_hex(&raw) != desc.sha256 {
        return OptionalOutcome::Damaged("picture.rgba size or SHA-256 mismatch".into());
    }
    match Picture::try_new(raw) {
        Ok(pic) => OptionalOutcome::Present(pic),
        Err(err) => OptionalOutcome::Damaged(format!("picture.rgba invalid: {err}")),
    }
}

/// Bounded forward local-header recovery for a torn archive (e.g., `machine.bin`
/// truncated mid-write, destroying the EOCD and Central Directory).
/// Per R3 §11.1: recovers ONLY media that are uniquely bounded in the intact prefix
/// and individually verify against a readable, known container-1 manifest.
fn recover_from_torn_zip(bytes: &[u8], zip_err: String) -> ArchiveInspection {
    let mut entries = Vec::new();
    let mut names = BTreeSet::new();
    let mut by_name = BTreeMap::new();
    let mut pos = 0usize;

    while pos + 30 <= bytes.len() && entries.len() < MAX_ZIP_ENTRIES {
        if u32_le(bytes, pos) != ZIP_LFH_SIG {
            break;
        }
        let flags = u16_le(bytes, pos + 6);
        let method = u16_le(bytes, pos + 8);
        let crc32 = u32_le(bytes, pos + 14);
        let comp_size = u32_le(bytes, pos + 18) as usize;
        let uncomp_size = u32_le(bytes, pos + 22) as usize;
        let name_len = u16_le(bytes, pos + 26) as usize;
        let extra_len = u16_le(bytes, pos + 28) as usize;

        // Reject encrypted, data-descriptor, ZIP64, or unsupported methods.
        if (flags & 0x0009) != 0
            || !matches!(method, ZIP_METHOD_STORED | ZIP_METHOD_DEFLATE)
            || comp_size == 0xFFFF_FFFF
            || uncomp_size == 0xFFFF_FFFF
        {
            break;
        }
        let Some(name_start) = pos.checked_add(30) else {
            break;
        };
        let Some(name_end) = name_start.checked_add(name_len) else {
            break;
        };
        let Some(data_start) = name_end.checked_add(extra_len) else {
            break;
        };
        let Some(data_end) = data_start.checked_add(comp_size) else {
            break;
        };
        if data_end > bytes.len() {
            break;
        }
        let Ok(name) = validate_ascii_member_name(&bytes[name_start..name_end]) else {
            break;
        };
        // Duplicate names make recovery ambiguous -> refuse.
        if !names.insert(name.clone()) {
            return damaged_empty(format!(
                "{zip_err}; ambiguous duplicate local member '{name}'"
            ));
        }
        let idx = entries.len();
        by_name.insert(name.clone(), idx);
        entries.push(ZipEntry {
            name,
            method,
            crc32,
            compressed_size: comp_size,
            uncompressed_size: uncomp_size,
            data_start,
            data_end,
        });
        pos = data_end;
    }

    if entries.is_empty() {
        return damaged_empty(zip_err);
    }
    let parsed = ParsedZip { entries, by_name };
    inspect_parsed_zip(bytes, &parsed, None, Some(zip_err))
}

// ---------------------------------------------------------------------------
// Minimal clean-room strict ZIP reader & writer (Stored=0, Deflate=8)
// ---------------------------------------------------------------------------

struct RawZipMember {
    name: String,
    method: u16,
    crc32: u32,
    uncompressed_size: usize,
    compressed_data: Vec<u8>,
}

impl RawZipMember {
    fn from_uncompressed(name: &str, data: &[u8], method: u16) -> Result<Self, ContainerError> {
        let _ = validate_ascii_member_name(name.as_bytes())
            .map_err(ContainerError::InvalidArchive)?;
        let crc32 = crc32_of(data);
        let compressed_data = match method {
            ZIP_METHOD_STORED => data.to_vec(),
            ZIP_METHOD_DEFLATE => {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(data)?;
                enc.finish()?
            }
            other => {
                return Err(ContainerError::InvalidArchive(format!(
                    "unsupported compression method {other}"
                )));
            }
        };
        Ok(Self {
            name: name.to_owned(),
            method,
            crc32,
            uncompressed_size: data.len(),
            compressed_data,
        })
    }
}

fn encode_zip_members(members: &[RawZipMember]) -> Result<Vec<u8>, ContainerError> {
    if members.len() > MAX_ZIP_ENTRIES {
        return Err(ContainerError::InvalidArchive(format!(
            "member count {} exceeds max {MAX_ZIP_ENTRIES}",
            members.len()
        )));
    }
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for member in members {
        let lfh_offset = u32::try_from(out.len())
            .map_err(|_| ContainerError::InvalidArchive("archive exceeds 4 GiB ZIP32 limit".into()))?;
        let comp_len = u32::try_from(member.compressed_data.len())
            .map_err(|_| ContainerError::InvalidArchive("compressed entry exceeds u32".into()))?;
        let uncomp_len = u32::try_from(member.uncompressed_size)
            .map_err(|_| ContainerError::InvalidArchive("uncompressed entry exceeds u32".into()))?;
        let name_bytes = member.name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| ContainerError::InvalidArchive("entry name too long".into()))?;

        // Local File Header (30 bytes + name)
        out.extend_from_slice(&ZIP_LFH_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&0u16.to_le_bytes()); // general purpose bit flag
        out.extend_from_slice(&member.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time (deterministic 0)
        out.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date (1980-01-01, deterministic)
        out.extend_from_slice(&member.crc32.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.extend_from_slice(&uncomp_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&member.compressed_data);

        // Central Directory Header (46 bytes + name)
        cd.extend_from_slice(&ZIP_CDH_SIG.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes()); // version made by (MS-DOS / portable)
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&0u16.to_le_bytes()); // flags
        cd.extend_from_slice(&member.method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
        cd.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date
        cd.extend_from_slice(&member.crc32.to_le_bytes());
        cd.extend_from_slice(&comp_len.to_le_bytes());
        cd.extend_from_slice(&uncomp_len.to_le_bytes());
        cd.extend_from_slice(&name_len.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| ContainerError::InvalidArchive("central directory offset exceeds u32".into()))?;
    let cd_size = u32::try_from(cd.len())
        .map_err(|_| ContainerError::InvalidArchive("central directory size exceeds u32".into()))?;
    let count = u16::try_from(members.len())
        .map_err(|_| ContainerError::InvalidArchive("entry count exceeds u16".into()))?;

    out.extend_from_slice(&cd);

    // End of Central Directory (22 bytes, no comment)
    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

#[derive(Clone, Debug)]
struct ZipEntry {
    name: String,
    method: u16,
    crc32: u32,
    compressed_size: usize,
    uncompressed_size: usize,
    data_start: usize,
    data_end: usize,
}

struct ParsedZip {
    entries: Vec<ZipEntry>,
    by_name: BTreeMap<String, usize>,
}

impl ParsedZip {
    fn by_name(&self, name: &str) -> Option<&ZipEntry> {
        self.by_name.get(name).map(|&idx| &self.entries[idx])
    }
}

fn parse_strict_zip(bytes: &[u8]) -> Result<ParsedZip, String> {
    if bytes.len() < 22 {
        return Err("file too small to be a ZIP archive".into());
    }
    // Strict no-comment / no-trailing-bytes EOCD check (allow standard ZIP comments?
    // R3 §11.2: "no overlaps, gaps, suffix data or extra streams", while R3 §7.1 says
    // "A file written by another tool that satisfies the subset is accepted".
    // So locate EOCD where pos + 22 + comment_len == bytes.len() AND require comment_len == 0
    // or clean EOCD at end.)
    let eocd_pos = bytes.len() - 22;
    if u32_le(bytes, eocd_pos) != ZIP_EOCD_SIG {
        return Err("missing or displaced ZIP End of Central Directory (trailing data or torn archive)".into());
    }
    let comment_len = u16_le(bytes, eocd_pos + 20) as usize;
    if comment_len != 0 {
        return Err("non-empty ZIP archive comment / trailing data rejected".into());
    }
    let disk_no = u16_le(bytes, eocd_pos + 4);
    let cd_disk = u16_le(bytes, eocd_pos + 6);
    let entries_disk = u16_le(bytes, eocd_pos + 8);
    let entries_total = u16_le(bytes, eocd_pos + 10);
    let cd_size = u32_le(bytes, eocd_pos + 12) as usize;
    let cd_offset = u32_le(bytes, eocd_pos + 16) as usize;

    if disk_no != 0 || cd_disk != 0 || entries_disk != entries_total {
        return Err("multi-disk ZIP archives are not supported".into());
    }
    if entries_total == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err("ZIP64 archives are not supported in container format 1".into());
    }
    let count = usize::from(entries_total);
    if count == 0 || count > MAX_ZIP_ENTRIES {
        return Err(format!("archive entry count {count} out of bounds (1..={MAX_ZIP_ENTRIES})"));
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| "central directory range overflow".to_owned())?;
    if cd_end != eocd_pos {
        return Err("gap or overlap between central directory and EOCD".into());
    }

    let mut entries = Vec::with_capacity(count);
    let mut by_name = BTreeMap::new();
    let mut spans = Vec::<(usize, usize)>::with_capacity(count);
    let mut total_uncompressed: u64 = 0;
    let mut cursor = cd_offset;

    for _ in 0..count {
        if cursor + 46 > cd_end {
            return Err("truncated central directory header".into());
        }
        if u32_le(bytes, cursor) != ZIP_CDH_SIG {
            return Err("invalid central directory signature".into());
        }
        let version_made_by = u16_le(bytes, cursor + 4);
        let flags = u16_le(bytes, cursor + 8);
        let method = u16_le(bytes, cursor + 10);
        let crc32 = u32_le(bytes, cursor + 16);
        let comp_size = u32_le(bytes, cursor + 20) as usize;
        let uncomp_size = u32_le(bytes, cursor + 24) as usize;
        let name_len = u16_le(bytes, cursor + 28) as usize;
        let extra_len = u16_le(bytes, cursor + 30) as usize;
        let entry_comment_len = u16_le(bytes, cursor + 32) as usize;
        let entry_disk = u16_le(bytes, cursor + 34);
        let external_attrs = u32_le(bytes, cursor + 38);
        let lfh_offset = u32_le(bytes, cursor + 42) as usize;

        if entry_disk != 0 {
            return Err("multi-disk entry rejected".into());
        }
        if (flags & 0x0001) != 0 {
            return Err("encrypted entry rejected".into());
        }
        if (flags & 0x0008) != 0 {
            return Err("data descriptor flag (bit 3) rejected".into());
        }
        if !matches!(method, ZIP_METHOD_STORED | ZIP_METHOD_DEFLATE) {
            return Err(format!("unsupported compression method {method}"));
        }
        if comp_size == 0xFFFF_FFFF || uncomp_size == 0xFFFF_FFFF || lfh_offset == 0xFFFF_FFFF {
            return Err("ZIP64 entry rejected".into());
        }
        // Reject Unix symlinks/special files/directories.
        if (version_made_by >> 8) == 3 {
            let unix_mode = (external_attrs >> 16) & 0o170_000;
            if unix_mode != 0 && unix_mode != 0o100_000 {
                return Err("non-regular Unix file mode (symlink/dir/special) rejected".into());
            }
        }
        if method == ZIP_METHOD_STORED && comp_size != uncomp_size {
            return Err("stored entry compressed_size != uncompressed_size".into());
        }

        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let next = name_end + extra_len + entry_comment_len;
        if next > cd_end {
            return Err("truncated central directory variable fields".into());
        }
        let name = validate_ascii_member_name(&bytes[name_start..name_end])?;
        if by_name.contains_key(&name) {
            return Err(format!("duplicate archive member '{name}'"));
        }

        // Cross-check Local File Header against Central Directory Header (R3 §11.1 & §11.2).
        if lfh_offset + 30 > cd_offset {
            return Err(format!("local header offset out of bounds for '{name}'"));
        }
        if u32_le(bytes, lfh_offset) != ZIP_LFH_SIG {
            return Err(format!("invalid local file header signature for '{name}'"));
        }
        let lfh_flags = u16_le(bytes, lfh_offset + 6);
        let lfh_method = u16_le(bytes, lfh_offset + 8);
        let lfh_crc32 = u32_le(bytes, lfh_offset + 14);
        let lfh_comp = u32_le(bytes, lfh_offset + 18) as usize;
        let lfh_uncomp = u32_le(bytes, lfh_offset + 22) as usize;
        let lfh_name_len = u16_le(bytes, lfh_offset + 26) as usize;
        let lfh_extra_len = u16_le(bytes, lfh_offset + 28) as usize;

        if lfh_flags != flags
            || lfh_method != method
            || lfh_crc32 != crc32
            || lfh_comp != comp_size
            || lfh_uncomp != uncomp_size
            || lfh_name_len != name_len
        {
            return Err(format!(
                "local header disagrees with central directory for '{name}'"
            ));
        }

        let lfh_name_start = lfh_offset + 30;
        let lfh_name_end = lfh_name_start + lfh_name_len;
        let data_start = lfh_name_end
            .checked_add(lfh_extra_len)
            .ok_or_else(|| "local header data offset overflow".to_owned())?;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| "local entry end overflow".to_owned())?;
        if data_end > cd_offset {
            return Err(format!("local entry '{name}' extends into central directory"));
        }
        if &bytes[lfh_name_start..lfh_name_end] != name.as_bytes() {
            return Err(format!(
                "local header filename disagrees with central directory for '{name}'"
            ));
        }

        total_uncompressed = total_uncompressed
            .checked_add(uncomp_size as u64)
            .ok_or_else(|| "total uncompressed size overflow".to_owned())?;
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err("total uncompressed archive size exceeds safety cap".into());
        }

        spans.push((lfh_offset, data_end));
        let idx = entries.len();
        by_name.insert(name.clone(), idx);
        entries.push(ZipEntry {
            name,
            method,
            crc32,
            compressed_size: comp_size,
            uncompressed_size: uncomp_size,
            data_start,
            data_end,
        });
        cursor = next;
    }

    if cursor != cd_end {
        return Err("central directory has trailing unparsed bytes".into());
    }

    // Verify exact contiguous packing with zero overlaps, zero prefix bytes, and zero gaps (R3 §11.2).
    spans.sort_by_key(|&(start, _)| start);
    let mut expected_pos = 0usize;
    for &(start, end) in &spans {
        if start < expected_pos {
            return Err("overlapping archive members detected".into());
        }
        if start > expected_pos {
            return Err("gap or unreferenced prefix/inter-member data detected".into());
        }
        expected_pos = end;
    }
    if expected_pos != cd_offset {
        return Err("gap between last local member and central directory".into());
    }

    Ok(ParsedZip { entries, by_name })
}

fn extract_member_bytes(
    archive_bytes: &[u8],
    entry: &ZipEntry,
    max_uncompressed: usize,
) -> Result<Vec<u8>, String> {
    if entry.uncompressed_size > max_uncompressed {
        return Err(format!(
            "member '{}' declared size {} exceeds cap {max_uncompressed}",
            entry.name, entry.uncompressed_size
        ));
    }
    let slice = archive_bytes
        .get(entry.data_start..entry.data_end)
        .ok_or_else(|| format!("member '{}' data range out of bounds", entry.name))?;
    let out = match entry.method {
        ZIP_METHOD_STORED => {
            if slice.len() != entry.uncompressed_size {
                return Err(format!("stored member '{}' length mismatch", entry.name));
            }
            slice.to_vec()
        }
        ZIP_METHOD_DEFLATE => {
            let mut decoder = DeflateDecoder::new(slice);
            let mut buf = Vec::with_capacity(entry.uncompressed_size.min(1024 * 1024));
            (&mut decoder)
                .take((entry.uncompressed_size as u64).saturating_add(1))
                .read_to_end(&mut buf)
                .map_err(|e| format!("deflate error in '{}': {e}", entry.name))?;
            if buf.len() != entry.uncompressed_size {
                return Err(format!(
                    "deflate member '{}' produced {} bytes (declared {})",
                    entry.name,
                    buf.len(),
                    entry.uncompressed_size
                ));
            }
            // Verify entire compressed stream was consumed (no trailing junk inside deflate entry).
            if decoder.total_in() as usize != entry.compressed_size {
                return Err(format!(
                    "deflate member '{}' left {} unconsumed compressed bytes",
                    entry.name,
                    entry.compressed_size.saturating_sub(decoder.total_in() as usize)
                ));
            }
            buf
        }
        other => return Err(format!("unsupported compression method {other}")),
    };
    let actual_crc = crc32_of(&out);
    if actual_crc != entry.crc32 {
        return Err(format!(
            "CRC-32 mismatch in '{}' (expected {:#010x}, got {actual_crc:#010x})",
            entry.name, entry.crc32
        ));
    }
    Ok(out)
}

fn validate_ascii_member_name(raw: &[u8]) -> Result<String, String> {
    if raw.is_empty() || raw.len() > 128 {
        return Err("member name length out of range (1..=128)".into());
    }
    if !raw.iter().all(|&b| (0x21..=0x7E).contains(&b)) {
        return Err("member name must be printable ASCII without whitespace or control chars".into());
    }
    let name = std::str::from_utf8(raw)
        .map_err(|_| "member name is not valid UTF-8".to_owned())?;
    if name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains("//")
    {
        return Err(format!("disallowed member name '{name}'"));
    }
    for comp in name.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(format!("path traversal rejected in member name '{name}'"));
        }
    }
    Ok(name.to_owned())
}

fn crc32_of(bytes: &[u8]) -> u32 {
    let mut h = Crc32Hasher::new();
    h.update(bytes);
    h.finalize()
}

#[inline]
fn u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}
