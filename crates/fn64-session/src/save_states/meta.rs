//! Metadata envelope for save-state slot files: 160x120 thumbnail, save
//! timestamp, and guest play time.
//!
//! Files written with [`encode_file_with_meta`] start with `MAGIC_V2`
//! (`fn64sta2`) and store the metadata ahead of the compressed session payload,
//! so the drawer can scan all four cards without inflating RDRAM. Legacy
//! `fn64stat` files written before metadata existed still decode cleanly.

use super::extension::{ExtensionCheckpoint, EXTENSION_CHECKPOINT_LEN};
use super::profile::ModProfileStatePolicy;
use super::{
    decode_v1_payload, StateFileError, FORMAT_VERSION, MAGIC, MAX_FILE_BYTES, MAX_PAYLOAD_BYTES,
};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Card thumbnail dimensions in pixels (4:3).
pub const THUMBNAIL_WIDTH: u32 = 160;
pub const THUMBNAIL_HEIGHT: u32 = 120;
pub const THUMBNAIL_RGBA_LEN: usize =
    (THUMBNAIL_WIDTH as usize) * (THUMBNAIL_HEIGHT as usize) * 4;

/// N64 master clock frequency (93.75 MHz), used to convert `sim_time()` into
/// guest play time seconds.
pub const MASTER_CLOCK_HZ: u64 = 93_750_000;

pub(super) const MAGIC_V2: [u8; 8] = *b"fn64sta2";
const META_FORMAT_VERSION: u8 = 1;
const FLAG_SAVED_AT: u8 = 1 << 0;
const FLAG_PLAY_TIME: u8 = 1 << 1;
const FLAG_THUMBNAIL: u8 = 1 << 2;
const FLAG_MEMORY_RULES_DIGEST: u8 = 1 << 3;
const FLAG_MEMORY_RULES_FIRED: u8 = 1 << 4;
const FLAG_MOD_PROFILE: u8 = 1 << 5;
const FLAG_EXTENSION_CHECKPOINT: u8 = 1 << 6;
const KNOWN_FLAGS: u8 = FLAG_SAVED_AT
    | FLAG_PLAY_TIME
    | FLAG_THUMBNAIL
    | FLAG_MEMORY_RULES_DIGEST
    | FLAG_MEMORY_RULES_FIRED
    | FLAG_MOD_PROFILE
    | FLAG_EXTENSION_CHECKPOINT;

/// Bounds what a damaged file can make metadata scanning read or allocate.
const MAX_META_BYTES: u32 = 256 * 1024;
/// Fixed bytes ahead of `meta_bytes` in a v2 file: magic(8) + format(4) +
/// rom_sha256(32) + meta_sha256(32) + meta_len(4).
const V2_PREFIX_LEN: u64 = 8 + 4 + 32 + 32 + 4;
/// Minimum v1 header size: magic(8) + format(4) + rom_sha256(32) + checksum(32).
const V1_HEADER_LEN: u64 = 8 + 4 + 32 + 32;

/// A validated 160x120 RGBA8888 thumbnail attached to a save state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotThumbnail {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl SlotThumbnail {
    /// Construct a thumbnail if its dimensions are 160x120 and its buffer has
    /// the exact RGBA8888 length.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Option<Self> {
        if width == THUMBNAIL_WIDTH
            && height == THUMBNAIL_HEIGHT
            && rgba.len() == THUMBNAIL_RGBA_LEN
        {
            Some(Self { width, height, rgba })
        } else {
            None
        }
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

/// Optional metadata carried alongside a save state for card display and
/// simulation-policy compatibility checks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlotMeta {
    pub saved_at_unix_ms: Option<u64>,
    pub play_time_secs: Option<u64>,
    pub thumbnail: Option<SlotThumbnail>,
    /// Canonical SHA-256 of active simulation memory rules at capture time.
    /// `None` for rule-free or disabled sessions (omitted from the wire header
    /// for zero delta).
    pub memory_rules_digest: Option<[u8; 32]>,
    /// Sequence numbers of `WriteOnce` rules that had already fired at capture
    /// time (omitted when empty).
    pub memory_rules_fired_sequences: Vec<u64>,
    /// Mod-profile receipt (`R`) and simulation policy (`S`) carried in flag
    /// bit 5 when a mod profile is active (`None` for unprofiled sessions for
    /// zero wire delta).
    pub mod_profile: Option<ModProfileStatePolicy>,
    /// Deterministic 340-byte WASM extension checkpoint carried in flag bit 6
    /// (legal only alongside bit 5; omitted when unarmed for zero wire delta).
    pub extension_checkpoint: Option<ExtensionCheckpoint>,
}

impl SlotMeta {
    pub fn from_system_time(
        saved_at: SystemTime,
        play_time_secs: Option<u64>,
        thumbnail: Option<SlotThumbnail>,
    ) -> Self {
        Self {
            saved_at_unix_ms: system_time_to_unix_ms(saved_at),
            play_time_secs,
            thumbnail,
            memory_rules_digest: None,
            memory_rules_fired_sequences: Vec::new(),
            mod_profile: None,
            extension_checkpoint: None,
        }
    }

    pub fn with_mod_profile(mut self, mod_profile: Option<ModProfileStatePolicy>) -> Self {
        self.mod_profile = mod_profile;
        self
    }

    pub fn with_extension_checkpoint(
        mut self,
        checkpoint: Option<ExtensionCheckpoint>,
    ) -> Self {
        self.extension_checkpoint = checkpoint;
        self
    }

    /// Attach the calling thread's active simulation memory-rule manifest
    /// digest and fired `WriteOnce` sequence numbers, if any. Leaves both empty
    /// when no simulation rules are active.
    pub fn with_live_memory_rules(mut self) -> Self {
        let digest = fn64_abi::memory_rules::active_simulation_rules_digest();
        self.memory_rules_digest = digest;
        self.memory_rules_fired_sequences = if digest.is_some() {
            fn64_abi::memory_rules::fired_write_once_sequence_numbers()
        } else {
            Vec::new()
        };
        self
    }

    pub fn saved_at(&self) -> Option<SystemTime> {
        self.saved_at_unix_ms.map(|ms| UNIX_EPOCH + Duration::from_millis(ms))
    }
}

pub(super) fn system_time_to_unix_ms(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
}

pub(super) fn now_unix_ms() -> Option<u64> {
    system_time_to_unix_ms(SystemTime::now())
}

pub(super) fn encode_meta(meta: &SlotMeta) -> Vec<u8> {
    let mut flags = 0u8;
    if meta.saved_at_unix_ms.is_some() {
        flags |= FLAG_SAVED_AT;
    }
    if meta.play_time_secs.is_some() {
        flags |= FLAG_PLAY_TIME;
    }
    if meta.thumbnail.is_some() {
        flags |= FLAG_THUMBNAIL;
    }
    if meta.memory_rules_digest.is_some() {
        flags |= FLAG_MEMORY_RULES_DIGEST;
    }
    if !meta.memory_rules_fired_sequences.is_empty() {
        flags |= FLAG_MEMORY_RULES_FIRED;
    }
    if meta.mod_profile.is_some() {
        flags |= FLAG_MOD_PROFILE;
    }
    if meta.extension_checkpoint.is_some() {
        assert!(
            meta.mod_profile.is_some(),
            "extension checkpoint flag bit 6 requires mod_profile flag bit 5"
        );
        flags |= FLAG_EXTENSION_CHECKPOINT;
    }
    let mut out = Vec::new();
    out.push(META_FORMAT_VERSION);
    out.push(flags);
    if let Some(ms) = meta.saved_at_unix_ms {
        out.extend_from_slice(&ms.to_le_bytes());
    }
    if let Some(secs) = meta.play_time_secs {
        out.extend_from_slice(&secs.to_le_bytes());
    }
    if let Some(thumb) = &meta.thumbnail {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        let compressed = encoder
            .write_all(thumb.rgba())
            .and_then(|()| encoder.finish())
            .expect("compressing thumbnail into memory cannot fail");
        out.extend_from_slice(&(thumb.width() as u16).to_le_bytes());
        out.extend_from_slice(&(thumb.height() as u16).to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&compressed);
    }
    if let Some(digest) = meta.memory_rules_digest {
        out.extend_from_slice(&digest);
    }
    if !meta.memory_rules_fired_sequences.is_empty() {
        let count = u32::try_from(meta.memory_rules_fired_sequences.len())
            .expect("fired sequence count fits u32");
        out.extend_from_slice(&count.to_le_bytes());
        for &seq in &meta.memory_rules_fired_sequences {
            out.extend_from_slice(&seq.to_le_bytes());
        }
    }
    if let Some(profile) = meta.mod_profile {
        out.extend_from_slice(&profile.receipt_sha256);
        out.extend_from_slice(&profile.simulation_policy_sha256);
    }
    if let Some(cp) = meta.extension_checkpoint {
        out.extend_from_slice(&cp.encode());
    }
    out
}

pub(super) fn decode_meta(mut bytes: &[u8]) -> Result<SlotMeta, StateFileError> {
    let (&version, rest) = bytes.split_first().ok_or(StateFileError::Damaged)?;
    if version != META_FORMAT_VERSION {
        return Err(StateFileError::Damaged);
    }
    let (&flags, rest) = rest.split_first().ok_or(StateFileError::Damaged)?;
    if flags & !KNOWN_FLAGS != 0 {
        return Err(StateFileError::Damaged);
    }
    bytes = rest;

    let saved_at_unix_ms = if flags & FLAG_SAVED_AT != 0 {
        let (raw, rest) = bytes.split_first_chunk::<8>().ok_or(StateFileError::Damaged)?;
        bytes = rest;
        Some(u64::from_le_bytes(*raw))
    } else {
        None
    };

    let play_time_secs = if flags & FLAG_PLAY_TIME != 0 {
        let (raw, rest) = bytes.split_first_chunk::<8>().ok_or(StateFileError::Damaged)?;
        bytes = rest;
        Some(u64::from_le_bytes(*raw))
    } else {
        None
    };

    let thumbnail = if flags & FLAG_THUMBNAIL != 0 {
        let (w_raw, rest) = bytes.split_first_chunk::<2>().ok_or(StateFileError::Damaged)?;
        let (h_raw, rest) = rest.split_first_chunk::<2>().ok_or(StateFileError::Damaged)?;
        let (len_raw, rest) = rest.split_first_chunk::<4>().ok_or(StateFileError::Damaged)?;
        let width = u32::from(u16::from_le_bytes(*w_raw));
        let height = u32::from(u16::from_le_bytes(*h_raw));
        let compressed_len = u32::from_le_bytes(*len_raw) as usize;
        if rest.len() < compressed_len {
            return Err(StateFileError::Damaged);
        }
        let (compressed, rest) = rest.split_at(compressed_len);
        bytes = rest;
        let mut rgba = Vec::new();
        flate2::read::ZlibDecoder::new(compressed)
            .take(THUMBNAIL_RGBA_LEN as u64 + 1)
            .read_to_end(&mut rgba)
            .map_err(|_| StateFileError::Damaged)?;
        let thumb = SlotThumbnail::new(width, height, rgba).ok_or(StateFileError::Damaged)?;
        Some(thumb)
    } else {
        None
    };

    let memory_rules_digest = if flags & FLAG_MEMORY_RULES_DIGEST != 0 {
        let (raw, rest) = bytes.split_first_chunk::<32>().ok_or(StateFileError::Damaged)?;
        bytes = rest;
        Some(*raw)
    } else {
        None
    };

    let memory_rules_fired_sequences = if flags & FLAG_MEMORY_RULES_FIRED != 0 {
        let (count_raw, mut rest) = bytes.split_first_chunk::<4>().ok_or(StateFileError::Damaged)?;
        let count = u32::from_le_bytes(*count_raw) as usize;
        if count > fn64_abi::memory_rules::MAX_RULES_PER_GROUP {
            return Err(StateFileError::Damaged);
        }
        let mut seqs = Vec::with_capacity(count);
        for _ in 0..count {
            let (seq_raw, tail) = rest.split_first_chunk::<8>().ok_or(StateFileError::Damaged)?;
            seqs.push(u64::from_le_bytes(*seq_raw));
            rest = tail;
        }
        bytes = rest;
        seqs
    } else {
        Vec::new()
    };

    let mod_profile = if flags & FLAG_MOD_PROFILE != 0 {
        let (receipt_raw, rest) = bytes.split_first_chunk::<32>().ok_or(StateFileError::Damaged)?;
        let (sim_raw, rest) = rest.split_first_chunk::<32>().ok_or(StateFileError::Damaged)?;
        bytes = rest;
        Some(ModProfileStatePolicy {
            receipt_sha256: *receipt_raw,
            simulation_policy_sha256: *sim_raw,
        })
    } else {
        None
    };

    let extension_checkpoint = if flags & FLAG_EXTENSION_CHECKPOINT != 0 {
        if flags & FLAG_MOD_PROFILE == 0 {
            return Err(StateFileError::Damaged);
        }
        let (raw, rest) = bytes
            .split_first_chunk::<EXTENSION_CHECKPOINT_LEN>()
            .ok_or(StateFileError::Damaged)?;
        bytes = rest;
        let cp = ExtensionCheckpoint::decode(raw).map_err(|_| StateFileError::Damaged)?;
        Some(cp)
    } else {
        None
    };

    if !bytes.is_empty() {
        return Err(StateFileError::Damaged);
    }
    Ok(SlotMeta {
        saved_at_unix_ms,
        play_time_secs,
        thumbnail,
        memory_rules_digest,
        memory_rules_fired_sequences,
        mod_profile,
        extension_checkpoint,
    })
}

/// Wrap a captured session and its card metadata for `rom_sha256`.
pub fn encode_file_with_meta(rom_sha256: [u8; 32], meta: &SlotMeta, payload: &[u8]) -> Vec<u8> {
    let meta_bytes = encode_meta(meta);
    let meta_len = u32::try_from(meta_bytes.len()).expect("encoded metadata fits u32");
    assert!(meta_len <= MAX_META_BYTES, "encoded metadata exceeded limit");
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let compressed = encoder
        .write_all(payload)
        .and_then(|()| encoder.finish())
        .expect("compressing into memory cannot fail");
    [
        &MAGIC_V2[..],
        &FORMAT_VERSION.to_le_bytes(),
        &rom_sha256,
        &Sha256::digest(&meta_bytes),
        &meta_len.to_le_bytes(),
        &meta_bytes,
        &Sha256::digest(&compressed),
        &compressed,
    ]
    .concat()
}

/// Decode either a metadata-bearing v2 file (`fn64sta2`) or a legacy v1 file
/// (`fn64stat`).
pub fn decode_file_with_meta(
    rom_sha256: [u8; 32],
    file: &[u8],
) -> Result<(SlotMeta, Vec<u8>), StateFileError> {
    if let Some(rest) = file.strip_prefix(&MAGIC_V2) {
        let (version, rest) = rest.split_first_chunk().ok_or(StateFileError::Damaged)?;
        let found = u32::from_le_bytes(*version);
        if found != FORMAT_VERSION {
            return Err(StateFileError::OtherFormat { found });
        }
        let (saved_rom, rest) = rest.split_first_chunk::<32>().ok_or(StateFileError::Damaged)?;
        if *saved_rom != rom_sha256 {
            return Err(StateFileError::OtherRom);
        }
        let (meta_checksum, rest) =
            rest.split_first_chunk::<32>().ok_or(StateFileError::Damaged)?;
        let (meta_len_raw, rest) = rest.split_first_chunk::<4>().ok_or(StateFileError::Damaged)?;
        let meta_len = u32::from_le_bytes(*meta_len_raw);
        if meta_len > MAX_META_BYTES || rest.len() < meta_len as usize {
            return Err(StateFileError::Damaged);
        }
        let (meta_bytes, rest) = rest.split_at(meta_len as usize);
        if Sha256::digest(meta_bytes)[..] != meta_checksum[..] {
            return Err(StateFileError::Damaged);
        }
        let meta = decode_meta(meta_bytes)?;
        let (state_checksum, compressed) =
            rest.split_first_chunk::<32>().ok_or(StateFileError::Damaged)?;
        if Sha256::digest(compressed)[..] != state_checksum[..] {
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
        return Ok((meta, payload));
    }
    if let Some(rest) = file.strip_prefix(&MAGIC) {
        let payload = decode_v1_payload(rom_sha256, rest)?;
        return Ok((SlotMeta::default(), payload));
    }
    Err(StateFileError::NotAState)
}

/// The state SHA-256 recorded in an intact file's header.
pub(super) fn state_checksum(file: &[u8]) -> Option<[u8; 32]> {
    let at = if file.starts_with(&MAGIC_V2) {
        let meta_len = file.get(76..80)?.try_into().ok()?;
        V2_PREFIX_LEN as usize + u32::from_le_bytes(meta_len) as usize
    } else {
        44
    };
    file.get(at..at + 32)?.try_into().ok()
}

/// Preserve an incompatible slot before replacing it. Its metadata and
/// payload can have a different schema, so keep the envelope verbatim.
pub fn archive_other_format(rom: [u8; 32], path: &Path) -> Result<(), StateFileError> {
    let mut file = match std::fs::File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let mut header = [0; 44];
    match read_exact_or_damaged(&mut file, &mut header) {
        Err(StateFileError::Damaged) => return Ok(()),
        result => result?,
    }
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if version == FORMAT_VERSION || !(header.starts_with(&MAGIC_V2) || header.starts_with(&MAGIC)) {
        return Ok(());
    }
    if header[12..] != rom {
        return Err(StateFileError::OtherRom);
    }
    let mut bytes = header.to_vec();
    file.take(MAX_FILE_BYTES + 1 - header.len() as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(StateFileError::Damaged);
    }
    let digest = Sha256::digest(&bytes);
    let archived = path.with_extension(format!("v{version}-{digest:x}.fn64state"));
    match super::files::write_new(&archived, &bytes) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    if !archived.symlink_metadata()?.is_file() || std::fs::read(&archived)? != bytes {
        return Err(StateFileError::Damaged);
    }
    Ok(())
}

/// Read only the header and metadata of `path` without inflating the saved
/// session payload. Legacy `fn64stat` files return their filesystem modified
/// time with no thumbnail or play time.
pub fn read_file_meta(rom_sha256: [u8; 32], path: &Path) -> Result<SlotMeta, StateFileError> {
    let file = std::fs::File::open(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => StateFileError::Empty,
        _ => error.into(),
    })?;
    read_opened_file_meta(rom_sha256, file)
}

pub(super) fn read_opened_file_meta(
    rom_sha256: [u8; 32],
    mut file: std::fs::File,
) -> Result<SlotMeta, StateFileError> {
    let fs_meta = file.metadata()?;
    let file_len = fs_meta.len();
    if file_len > MAX_FILE_BYTES {
        return Err(StateFileError::Damaged);
    }
    let mtime_ms = fs_meta.modified().ok().and_then(system_time_to_unix_ms);

    let mut magic = [0u8; 8];
    read_exact_or_damaged(&mut file, &mut magic)?;
    if magic == MAGIC_V2 {
        let mut header = [0u8; 4 + 32 + 32 + 4];
        read_exact_or_damaged(&mut file, &mut header)?;
        let found = u32::from_le_bytes(header[0..4].try_into().unwrap());
        if found != FORMAT_VERSION {
            return Err(StateFileError::OtherFormat { found });
        }
        if header[4..36] != rom_sha256 {
            return Err(StateFileError::OtherRom);
        }
        let meta_checksum = &header[36..68];
        let meta_len = u32::from_le_bytes(header[68..72].try_into().unwrap());
        if meta_len > MAX_META_BYTES {
            return Err(StateFileError::Damaged);
        }
        let min_len = V2_PREFIX_LEN + u64::from(meta_len) + 32;
        if file_len < min_len {
            return Err(StateFileError::Damaged);
        }
        let mut meta_bytes = vec![0u8; meta_len as usize];
        read_exact_or_damaged(&mut file, &mut meta_bytes)?;
        if Sha256::digest(&meta_bytes)[..] != meta_checksum[..] {
            return Err(StateFileError::Damaged);
        }
        let mut meta = decode_meta(&meta_bytes)?;
        if meta.saved_at_unix_ms.is_none() {
            meta.saved_at_unix_ms = mtime_ms;
        }
        return Ok(meta);
    }
    if magic == MAGIC {
        if file_len < V1_HEADER_LEN {
            return Err(StateFileError::Damaged);
        }
        let mut header = [0u8; 4 + 32];
        read_exact_or_damaged(&mut file, &mut header)?;
        let found = u32::from_le_bytes(header[0..4].try_into().unwrap());
        if found != FORMAT_VERSION {
            return Err(StateFileError::OtherFormat { found });
        }
        if header[4..36] != rom_sha256 {
            return Err(StateFileError::OtherRom);
        }
        return Ok(SlotMeta {
            saved_at_unix_ms: mtime_ms,
            play_time_secs: None,
            thumbnail: None,
            memory_rules_digest: None,
            memory_rules_fired_sequences: Vec::new(),
            mod_profile: None,
            extension_checkpoint: None,
        });
    }
    Err(StateFileError::NotAState)
}

fn read_exact_or_damaged(file: &mut std::fs::File, buf: &mut [u8]) -> Result<(), StateFileError> {
    file.read_exact(buf).map_err(|error| match error.kind() {
        io::ErrorKind::UnexpectedEof => StateFileError::Damaged,
        _ => error.into(),
    })
}

/// Verify header, metadata SHA-256, and compressed state SHA-256 of `path`
/// without inflating the multi-MiB session payload. Also returns the verified
/// state SHA-256, which identifies the session the file holds right now.
pub(super) fn verify_file_integrity_and_meta(
    rom_sha256: [u8; 32],
    path: &Path,
) -> Result<(SlotMeta, [u8; 32]), StateFileError> {
    let file = std::fs::File::open(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => StateFileError::Empty,
        _ => error.into(),
    })?;
    verify_opened_file_integrity_and_meta(rom_sha256, file)
}

pub(super) fn verify_opened_file_integrity_and_meta(
    rom_sha256: [u8; 32],
    mut file: std::fs::File,
) -> Result<(SlotMeta, [u8; 32]), StateFileError> {
    let fs_meta = file.metadata()?;
    let file_len = fs_meta.len();
    if file_len > MAX_FILE_BYTES {
        return Err(StateFileError::Damaged);
    }
    let mtime_ms = fs_meta.modified().ok().and_then(system_time_to_unix_ms);

    let mut magic = [0u8; 8];
    read_exact_or_damaged(&mut file, &mut magic)?;
    if magic == MAGIC_V2 {
        let mut header = [0u8; 4 + 32 + 32 + 4];
        read_exact_or_damaged(&mut file, &mut header)?;
        let found = u32::from_le_bytes(header[0..4].try_into().unwrap());
        if found != FORMAT_VERSION {
            return Err(StateFileError::OtherFormat { found });
        }
        if header[4..36] != rom_sha256 {
            return Err(StateFileError::OtherRom);
        }
        let meta_checksum = &header[36..68];
        let meta_len = u32::from_le_bytes(header[68..72].try_into().unwrap());
        if meta_len > MAX_META_BYTES {
            return Err(StateFileError::Damaged);
        }
        let min_len = V2_PREFIX_LEN + u64::from(meta_len) + 32;
        if file_len < min_len {
            return Err(StateFileError::Damaged);
        }
        let mut meta_bytes = vec![0u8; meta_len as usize];
        read_exact_or_damaged(&mut file, &mut meta_bytes)?;
        if Sha256::digest(&meta_bytes)[..] != meta_checksum[..] {
            return Err(StateFileError::Damaged);
        }
        let mut meta = decode_meta(&meta_bytes)?;
        if meta.saved_at_unix_ms.is_none() {
            meta.saved_at_unix_ms = mtime_ms;
        }
        let mut state_checksum = [0u8; 32];
        read_exact_or_damaged(&mut file, &mut state_checksum)?;
        verify_stream_sha256(&mut file, &state_checksum)?;
        return Ok((meta, state_checksum));
    }
    if magic == MAGIC {
        if file_len < V1_HEADER_LEN {
            return Err(StateFileError::Damaged);
        }
        let mut header = [0u8; 4 + 32 + 32];
        read_exact_or_damaged(&mut file, &mut header)?;
        let found = u32::from_le_bytes(header[0..4].try_into().unwrap());
        if found != FORMAT_VERSION {
            return Err(StateFileError::OtherFormat { found });
        }
        if header[4..36] != rom_sha256 {
            return Err(StateFileError::OtherRom);
        }
        let state_checksum: [u8; 32] = header[36..68].try_into().unwrap();
        verify_stream_sha256(&mut file, &state_checksum)?;
        let meta = SlotMeta {
            saved_at_unix_ms: mtime_ms,
            play_time_secs: None,
            thumbnail: None,
            memory_rules_digest: None,
            memory_rules_fired_sequences: Vec::new(),
            mod_profile: None,
            extension_checkpoint: None,
        };
        return Ok((meta, state_checksum));
    }
    Err(StateFileError::NotAState)
}

fn verify_stream_sha256(file: &mut std::fs::File, expected: &[u8]) -> Result<(), StateFileError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_FILE_BYTES {
            return Err(StateFileError::Damaged);
        }
        hasher.update(&buf[..n]);
    }
    if hasher.finalize()[..] != expected[..] {
        return Err(StateFileError::Damaged);
    }
    Ok(())
}
