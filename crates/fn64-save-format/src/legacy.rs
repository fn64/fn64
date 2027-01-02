//! Removable legacy development-save (`.fn64state`) in-game media recovery module.
//!
//! Spec references:
//! - Save-Format Spec R4 §6.1–§6.3 (isolated module that can be deleted whole)
//!
//! ## Contract
//! - Reads older `.fn64state` development files (`fn64stat` and `fn64sta2` wrappers)
//!   strictly read-only without modifying, moving, or deleting the source file.
//! - NEVER loads or converts console state; ONLY recovers in-game cartridge save
//!   (EEPROM/SRAM/Flash) and Controller Pak (ports 1..=4) images.
//! - Supports format versions **1**, **2** (shared reader — identical layout; only
//!   FPU register meaning changed in #980, which recovery does not use), and **25**.
//!   Versions 3..=24 and >= 26 are refused cleanly while leaving the file untouched.
//! - Parses ONLY the front of the decompressed payload: `runner` -> `executor` (paks)
//!   -> `fabric` (cartridge bytes + `pending_eeprom_write`). Everything after
//!   `fabric.cartridge` (`host`, `rsp_phase`, `rdp_work`, `mmio`, `renderer`, `rdram`)
//!   is ignored.
//! - If an unfinished EEPROM write is recorded (`pending_eeprom_write.is_some()`),
//!   reports `CartridgeRecovery::UnfinishedEepromWrite` and refuses to apply the
//!   half-written cartridge image (R4 §6.2).
//! - Emits a verified media-only `.fn64save` archive via [`recover_to_media_archive`].

use std::fs::File;
use std::io::Read;
use std::path::Path;

use super::compression::read::ZlibDecoder;
use sha2::{Digest, Sha256};

use crate::container::{write_archive, ContainerError, MediaItem, SaveArchiveBuilder};
use crate::manifest::{Card, MediaKind, CONTROLLER_PAK_BANK_BYTES};

const MAGIC_V1: [u8; 8] = *b"fn64stat";
const MAGIC_V2: [u8; 8] = *b"fn64sta2";
const MAX_LEGACY_FILE_BYTES: u64 = 64 << 20;
const MAX_LEGACY_META_BYTES: u32 = 256 * 1024;
const MAX_LEGACY_PAYLOAD_BYTES: u64 = 64 << 20;
const MAX_ICACHE_TAGS: usize = 4096;
const MAX_DCACHE_TAGS: usize = 4096;
const MAX_EXACT_CACHE_WORDS: usize = 65_536;
const MAX_STALLED_DPC_WORDS: usize = 4096;
const MAX_LEGACY_EVENTS: usize = 1024;
const MAX_LEGACY_RETIREMENTS: usize = 1024;
const MAX_CARTRIDGE_SAVE_BYTES: usize = 128 * 1024;

/// Wrapper kind detected on a legacy `.fn64state` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyWrapper {
    /// Original `fn64stat` envelope (no metadata section).
    Fn64Stat,
    /// Metadata-bearing `fn64sta2` envelope.
    Fn64Sta2,
}

/// Cartridge save recovery outcome from a legacy `.fn64state` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CartridgeRecovery {
    /// The legacy file had no cartridge save mounted.
    Absent,
    /// An unfinished EEPROM write was in flight (`pending_eeprom_write` present).
    /// Per R4 §6.2: report "the game was still writing its save" and do not apply.
    UnfinishedEepromWrite,
    /// Intact cartridge save bytes and inferred chip kind.
    Recovered { kind: MediaKind, bytes: Vec<u8> },
}

/// One Controller Pak recovered from a legacy `.fn64state` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredLegacyPak {
    /// Controller port 1..=4.
    pub port: u8,
    pub banks: u8,
    pub active_bank: u8,
    pub bytes: Vec<u8>,
}

/// Complete recovery report for one legacy `.fn64state` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyRecoveryReport {
    pub wrapper: LegacyWrapper,
    pub format_version: u32,
    pub rom_sha256: [u8; 32],
    pub cartridge: CartridgeRecovery,
    pub controller_paks: Vec<RecoveredLegacyPak>,
}

impl LegacyRecoveryReport {
    pub fn rom_sha256_hex(&self) -> String {
        self.rom_sha256.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn has_recoverable_media(&self) -> bool {
        matches!(self.cartridge, CartridgeRecovery::Recovered { .. })
            || !self.controller_paks.is_empty()
    }

    /// Plain-English player summary per Spec R4 §6.2.
    pub fn player_summary(&self) -> &'static str {
        if self.has_recoverable_media() {
            "Made with an early fn64. It can't be loaded, but the in-game save inside it can be recovered."
        } else if matches!(self.cartridge, CartridgeRecovery::UnfinishedEepromWrite) {
            "Made with an early fn64. The game was still writing its save, so it can't be recovered."
        } else {
            "Made with an early fn64. It can't be loaded and holds no in-game save."
        }
    }

    /// Build a verified media-only `.fn64save` archive from the recovered media.
    pub fn to_media_only_archive(
        &self,
        save_id: String,
        card: Option<Card>,
    ) -> Result<Vec<u8>, LegacyRecoveryError> {
        let mut media = Vec::new();
        if let CartridgeRecovery::Recovered { kind, bytes } = &self.cartridge {
            media.push(
                MediaItem::cartridge(*kind, bytes.clone())
                    .map_err(|e| LegacyRecoveryError::Archive(e.to_string()))?,
            );
        }
        for pak in &self.controller_paks {
            media.push(
                MediaItem::controller_pak(pak.port, pak.banks, pak.active_bank, pak.bytes.clone())
                    .map_err(|e| LegacyRecoveryError::Archive(e.to_string()))?,
            );
        }
        if media.is_empty() {
            return Err(LegacyRecoveryError::NoRecoverableMedia);
        }
        let builder = SaveArchiveBuilder {
            save_id,
            revision: 1,
            game_sha256: self.rom_sha256_hex(),
            media,
            machine: None,
            session: None,
            extension_bin: None,
            card,
            picture: None,
        };
        write_archive(&builder).map_err(|e: ContainerError| LegacyRecoveryError::Archive(e.to_string()))
    }
}

/// Errors returned while inspecting or recovering from a legacy `.fn64state` file.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LegacyRecoveryError {
    #[error("not a legacy fn64 development save state")]
    NotLegacyState,
    #[error("unsupported legacy development format version {found} (recovery supports versions 1, 2, and 25)")]
    UnsupportedVersion { found: u32 },
    #[error("legacy save state is damaged: {0}")]
    Damaged(String),
    #[error("legacy save state contains no recoverable in-game media")]
    NoRecoverableMedia,
    #[error("failed to package recovered media: {0}")]
    Archive(String),
    #[error("I/O error: {0}")]
    Io(String),
}

/// Open a legacy `.fn64state` file strictly read-only and extract its in-game media.
pub fn recover_from_path_readonly(path: &Path) -> Result<LegacyRecoveryReport, LegacyRecoveryError> {
    let file = File::open(path).map_err(|e| LegacyRecoveryError::Io(e.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_LEGACY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| LegacyRecoveryError::Io(e.to_string()))?;
    if bytes.len() as u64 > MAX_LEGACY_FILE_BYTES {
        return Err(LegacyRecoveryError::Damaged(
            "legacy file exceeds maximum size cap".into(),
        ));
    }
    recover_from_bytes(&bytes)
}

/// Parse a legacy `.fn64state` byte buffer (`fn64stat` or `fn64sta2`, format 1, 2, or 25)
/// and extract cartridge save and Controller Pak images.
pub fn recover_from_bytes(file: &[u8]) -> Result<LegacyRecoveryReport, LegacyRecoveryError> {
    let (wrapper, format_version, rom_sha256, compressed) = unwrap_legacy_envelope(file)?;
    if !matches!(format_version, 1 | 2 | 25) {
        return Err(LegacyRecoveryError::UnsupportedVersion {
            found: format_version,
        });
    }

    let mut payload = Vec::new();
    ZlibDecoder::new(compressed)
        .take(MAX_LEGACY_PAYLOAD_BYTES + 1)
        .read_to_end(&mut payload)
        .map_err(|e| LegacyRecoveryError::Damaged(format!("zlib decompression failed: {e}")))?;
    if payload.len() as u64 > MAX_LEGACY_PAYLOAD_BYTES {
        return Err(LegacyRecoveryError::Damaged(
            "decompressed legacy payload exceeds safety cap".into(),
        ));
    }

    let mut reader = LegacyReader::new(&payload);
    let (controller_paks, cartridge) = match format_version {
        1 | 2 => parse_v1_v2_front(&mut reader)?,
        25 => parse_v25_front(&mut reader)?,
        found => return Err(LegacyRecoveryError::UnsupportedVersion { found }),
    };

    Ok(LegacyRecoveryReport {
        wrapper,
        format_version,
        rom_sha256,
        cartridge,
        controller_paks,
    })
}

/// Convenience helper: recover from raw legacy bytes directly into a verified
/// media-only `.fn64save` archive.
pub fn recover_to_media_archive(
    legacy_bytes: &[u8],
    save_id: String,
    card: Option<Card>,
) -> Result<(LegacyRecoveryReport, Vec<u8>), LegacyRecoveryError> {
    let report = recover_from_bytes(legacy_bytes)?;
    let archive = report.to_media_only_archive(save_id, card)?;
    Ok((report, archive))
}

fn unwrap_legacy_envelope(
    file: &[u8],
) -> Result<(LegacyWrapper, u32, [u8; 32], &[u8]), LegacyRecoveryError> {
    if let Some(rest) = file.strip_prefix(&MAGIC_V2) {
        let (ver_raw, rest) = rest
            .split_first_chunk::<4>()
            .ok_or_else(|| LegacyRecoveryError::Damaged("truncated format version".into()))?;
        let found = u32::from_le_bytes(*ver_raw);
        let (rom_sha256, rest) = rest
            .split_first_chunk::<32>()
            .ok_or_else(|| LegacyRecoveryError::Damaged("truncated rom_sha256".into()))?;
        let (meta_checksum, rest) = rest
            .split_first_chunk::<32>()
            .ok_or_else(|| LegacyRecoveryError::Damaged("truncated meta_sha256".into()))?;
        let (meta_len_raw, rest) = rest
            .split_first_chunk::<4>()
            .ok_or_else(|| LegacyRecoveryError::Damaged("truncated meta_len".into()))?;
        let meta_len = u32::from_le_bytes(*meta_len_raw);
        if meta_len > MAX_LEGACY_META_BYTES || rest.len() < meta_len as usize {
            return Err(LegacyRecoveryError::Damaged("invalid meta_len".into()));
        }
        let (meta_bytes, rest) = rest.split_at(meta_len as usize);
        if Sha256::digest(meta_bytes)[..] != meta_checksum[..] {
            return Err(LegacyRecoveryError::Damaged("metadata SHA-256 mismatch".into()));
        }
        let (state_checksum, compressed) = rest
            .split_first_chunk::<32>()
            .ok_or_else(|| LegacyRecoveryError::Damaged("truncated state_sha256".into()))?;
        if Sha256::digest(compressed)[..] != state_checksum[..] {
            return Err(LegacyRecoveryError::Damaged("payload SHA-256 mismatch".into()));
        }
        return Ok((LegacyWrapper::Fn64Sta2, found, *rom_sha256, compressed));
    }

    if let Some(rest) = file.strip_prefix(&MAGIC_V1) {
        let (ver_raw, rest) = rest
            .split_first_chunk::<4>()
            .ok_or_else(|| LegacyRecoveryError::Damaged("truncated format version".into()))?;
        let found = u32::from_le_bytes(*ver_raw);
        let (rom_sha256, rest) = rest
            .split_first_chunk::<32>()
            .ok_or_else(|| LegacyRecoveryError::Damaged("truncated rom_sha256".into()))?;
        let (state_checksum, compressed) = rest
            .split_first_chunk::<32>()
            .ok_or_else(|| LegacyRecoveryError::Damaged("truncated state_sha256".into()))?;
        if Sha256::digest(compressed)[..] != state_checksum[..] {
            return Err(LegacyRecoveryError::Damaged("payload SHA-256 mismatch".into()));
        }
        return Ok((LegacyWrapper::Fn64Stat, found, *rom_sha256, compressed));
    }

    Err(LegacyRecoveryError::NotLegacyState)
}

// ---------------------------------------------------------------------------
// Bounded legacy `state_codec` prefix reader
// ---------------------------------------------------------------------------

struct LegacyReader<'a> {
    bytes: &'a [u8],
}

impl<'a> LegacyReader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], LegacyRecoveryError> {
        let (head, tail) = self
            .bytes
            .split_at_checked(len)
            .ok_or_else(|| LegacyRecoveryError::Damaged(format!("truncated while reading {what}")))?;
        self.bytes = tail;
        Ok(head)
    }

    fn skip(&mut self, len: usize, what: &'static str) -> Result<(), LegacyRecoveryError> {
        let _ = self.take(len, what)?;
        Ok(())
    }

    fn read_u8(&mut self, what: &'static str) -> Result<u8, LegacyRecoveryError> {
        Ok(self.take(1, what)?[0])
    }

    fn read_bool(&mut self, what: &'static str) -> Result<bool, LegacyRecoveryError> {
        match self.read_u8(what)? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(LegacyRecoveryError::Damaged(format!(
                "invalid bool {v:#x} in {what}"
            ))),
        }
    }

    fn read_u64(&mut self, what: &'static str) -> Result<u64, LegacyRecoveryError> {
        let (bytes, rest) = self.bytes.split_first_chunk::<8>().ok_or_else(|| {
            LegacyRecoveryError::Damaged(format!("truncated while reading {what}"))
        })?;
        self.bytes = rest;
        Ok(u64::from_le_bytes(*bytes))
    }

    fn read_count(
        &mut self,
        what: &'static str,
        max_count: usize,
        min_elem_bytes: usize,
    ) -> Result<usize, LegacyRecoveryError> {
        let raw = self.read_u64(what)?;
        let count = usize::try_from(raw).map_err(|_| {
            LegacyRecoveryError::Damaged(format!("{what} count {raw} overflows usize"))
        })?;
        if count > max_count {
            return Err(LegacyRecoveryError::Damaged(format!(
                "{what} count {count} exceeds cap {max_count}"
            )));
        }
        let min_bytes = count.checked_mul(min_elem_bytes).ok_or_else(|| {
            LegacyRecoveryError::Damaged(format!("{what} size arithmetic overflow"))
        })?;
        if min_bytes > self.bytes.len() {
            return Err(LegacyRecoveryError::Damaged(format!(
                "truncated while reading {what} ({count} items)"
            )));
        }
        Ok(count)
    }

    fn skip_option<F>(&mut self, what: &'static str, f: F) -> Result<(), LegacyRecoveryError>
    where
        F: FnOnce(&mut Self) -> Result<(), LegacyRecoveryError>,
    {
        if self.read_bool(what)? {
            f(self)?;
        }
        Ok(())
    }
}

/// Skip `SavedTlb` (32 entries × (u32, u64, u32, u32) = 640 bytes).
const SAVED_TLB_BYTES: usize = 32 * (4 + 8 + 4 + 4);

fn skip_vi_state(r: &mut LegacyReader<'_>) -> Result<(), LegacyRecoveryError> {
    r.skip_option("vi.mode_ptr", |r| r.skip(4, "u32"))?;
    r.skip_option("vi.next_mode_ptr", |r| r.skip(4, "u32"))?;
    let _ = r.read_bool("vi.next_mode_resets_overrides")?;
    r.skip_option("vi.special_features", |r| r.skip(4, "u32"))?;
    r.skip_option("vi.next_special_features", |r| r.skip(4, "u32"))?;
    for _ in 0..4 {
        r.skip_option("vi.scale", |r| r.skip(4, "f32"))?;
    }
    let _ = r.read_bool("vi.blanked")?;
    r.skip_option("vi.next_blanked", |r| {
        let _ = r.read_bool("bool")?;
        Ok(())
    })?;
    r.skip_option("vi.fade", |r| r.skip(2, "u16"))?;
    r.skip_option("vi.next_fade", |r| {
        r.skip_option("vi.next_fade.inner", |r| r.skip(2, "u16"))
    })?;
    let _ = r.read_bool("vi.repeat_line")?;
    r.skip_option("vi.next_repeat_line", |r| {
        let _ = r.read_bool("bool")?;
        Ok(())
    })?;
    r.skip_option("vi.current_framebuffer", |r| r.skip(4, "u32"))?;
    r.skip_option("vi.next_framebuffer", |r| r.skip(4, "u32"))?;
    r.skip(8, "vi.swap_count")?;
    r.skip_option("vi.retrace_target", |r| r.skip(8, "(u32,u32)"))?;
    r.skip(8, "vi.retrace_count+phase")?;
    Ok(())
}

fn read_controller_paks(
    r: &mut LegacyReader<'_>,
) -> Result<Vec<RecoveredLegacyPak>, LegacyRecoveryError> {
    let mut paks = Vec::new();
    for port_idx in 0..4u8 {
        if r.read_bool("controller_paks[i]")? {
            let banks = r.read_u8("pak.banks")?;
            if !matches!(banks, 1 | 2 | 4 | 8 | 16) {
                return Err(LegacyRecoveryError::Damaged(format!(
                    "invalid Controller Pak bank count {banks}"
                )));
            }
            let active_bank = r.read_u8("pak.active_bank")?;
            if active_bank >= banks {
                return Err(LegacyRecoveryError::Damaged(format!(
                    "invalid Controller Pak active_bank {active_bank} >= {banks}"
                )));
            }
            let byte_len = usize::from(banks) * CONTROLLER_PAK_BANK_BYTES;
            let raw = r.take(byte_len, "pak.raw")?.to_vec();
            paks.push(RecoveredLegacyPak {
                port: port_idx + 1,
                banks,
                active_bank,
                bytes: raw,
            });
        }
    }
    Ok(paks)
}

fn skip_pi_dma_request(r: &mut LegacyReader<'_>) -> Result<(), LegacyRecoveryError> {
    let dir = r.read_u8("pi.direction")?;
    if dir > 1 {
        return Err(LegacyRecoveryError::Damaged("invalid DmaDirection tag".into()));
    }
    r.skip(4, "pi.dram_addr")?;
    let dev_tag = r.read_u8("pi.device.tag")?;
    if dev_tag > 2 {
        return Err(LegacyRecoveryError::Damaged(
            "invalid PiDeviceAddress tag".into(),
        ));
    }
    r.skip(4, "pi.device.offset")?;
    r.skip(4, "pi.len")?;
    Ok(())
}

fn skip_stalled_dpc(r: &mut LegacyReader<'_>) -> Result<(), LegacyRecoveryError> {
    let src = r.read_u8("stalled_dpc.source")?;
    if src > 1 {
        return Err(LegacyRecoveryError::Damaged(
            "invalid DpcSubmissionSource tag".into(),
        ));
    }
    r.skip(12, "stalled_dpc header")?;
    let words = r.read_count("stalled_dpc.retained_words", MAX_STALLED_DPC_WORDS, 4)?;
    r.skip(words * 4, "stalled_dpc.retained_words")?;
    Ok(())
}

fn read_cartridge_bytes_and_pending_eeprom(
    r: &mut LegacyReader<'_>,
    has_v25_pi_buffer_and_latch: bool,
) -> Result<CartridgeRecovery, LegacyRecoveryError> {
    let bytes = if r.read_bool("cartridge.bytes")? {
        let len = r.read_count("cartridge.bytes.len", MAX_CARTRIDGE_SAVE_BYTES, 1)?;
        Some(r.take(len, "cartridge.bytes.data")?.to_vec())
    } else {
        None
    };

    if has_v25_pi_buffer_and_latch {
        r.skip(128, "cartridge.pi_buffer")?;
        r.skip(4, "cartridge.pi_bus_latch")?;
    }

    let has_pending_eeprom = r.read_bool("cartridge.pending_eeprom_write")?;
    if has_pending_eeprom {
        // PendingEepromWrite { offset: usize(u64), data: [u8; 8], ready_at: u64 }
        r.skip(8 + 8 + 8, "cartridge.pending_eeprom_write")?;
        return Ok(CartridgeRecovery::UnfinishedEepromWrite);
    }

    match bytes {
        None => Ok(CartridgeRecovery::Absent),
        Some(raw) => {
            let kind = infer_cartridge_kind_from_len(raw.len()).ok_or_else(|| {
                LegacyRecoveryError::Damaged(format!(
                    "unrecognized cartridge save length {} bytes",
                    raw.len()
                ))
            })?;
            Ok(CartridgeRecovery::Recovered { kind, bytes: raw })
        }
    }
}

fn infer_cartridge_kind_from_len(len: usize) -> Option<MediaKind> {
    match len {
        512 => Some(MediaKind::Eeprom4k),
        2048 => Some(MediaKind::Eeprom16k),
        32_768 => Some(MediaKind::Sram256k),
        131_072 => Some(MediaKind::Flash1m),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Format 1 & 2 front parser (`ef8d212c8`, `926b1ecf3`, `a589d3876`)
// ---------------------------------------------------------------------------

fn parse_v1_v2_front(
    r: &mut LegacyReader<'_>,
) -> Result<(Vec<RecoveredLegacyPak>, CartridgeRecovery), LegacyRecoveryError> {
    // 1. SavedRunner (v1/v2)
    r.skip(SAVED_TLB_BYTES, "v1.cpu.tlb")?;
    r.skip(32 * 8 + 8 + 8 + 32 * 8, "v1.cpu.gprs_hi_lo_fgrs")?;
    let _ = r.read_bool("v1.cpu.fpu_cond")?;
    r.skip(4, "v1.cpu.fcsr")?;
    r.skip_option("v1.cpu.ll_reservation", |r| r.skip(9, "(u64,u8)"))?;
    r.skip(8, "v1.cpu.cop0_count+compare")?;
    r.skip_option("v1.cpu.cop0_count_write", |r| r.skip(4, "u32"))?;
    r.skip_option("v1.cpu.cop0_compare_write", |r| r.skip(4, "u32"))?;
    let _ = r.read_bool("v1.cpu.cop0_cond")?;
    // cop0_status(4), cause(4), epc(4), error_epc(4), badvaddr(8), context(4), xcontext(8),
    // index(4), entry_lo0(4), entry_lo1(4), page_mask(4), wired(4), entry_hi(8),
    // random_phase(4), watch_lo(4), watch_hi(4), config(4), tag_lo(4), os_interrupt_mask(4)
    r.skip(4 * 4 + 8 + 4 + 8 + 5 * 4 + 8 + 6 * 4, "v1.cpu.cop0_tail")?;
    r.skip_option("v1.cpu.thread_return_pc", |r| r.skip(4, "u32"))?;
    r.skip(4, "v1.runner.pc")?;
    r.skip_option("v1.runner.shared_tlb", |r| {
        r.skip(SAVED_TLB_BYTES, "SavedTlb")
    })?;
    let icache_len = r.read_count("v1.runner.icache_tags", MAX_ICACHE_TAGS, 4)?;
    r.skip(icache_len * 4, "v1.runner.icache_tags")?;

    // 2. ExecutorState (v1/v2)
    r.skip_option("v1.exec.continuing", |r| r.skip(4, "u32"))?;
    let _ = r.read_bool("v1.exec.continuing_interrupts_masked")?;
    r.skip_option("v1.exec.last_resumed_thread", |r| r.skip(4, "u32"))?;
    // sim_time(8), os_time_bias(8), cp0_count(4), cp0_count_phase(1), cp0_compare(4)
    r.skip(8 + 8 + 4 + 1 + 4, "v1.exec.clocks")?;
    let _ = r.read_bool("v1.exec.cp0_timer_pending")?;
    r.skip(4, "v1.exec.thread")?;
    r.skip(1, "v1.exec.rcp_interrupt_mask")?;
    skip_vi_state(r)?;
    r.skip_option("v1.exec.retrace", |r| r.skip(16, "(u64,u64)"))?;
    let paks = read_controller_paks(r)?;

    // 3. DeviceFabricState (v1/v2)
    r.skip(8 + 4 + 4 + 4, "v1.fab.now_pi")?;
    r.skip_option("v1.fab.cart_write", |r| r.skip(12, "(u32,u64)"))?;
    r.skip(8, "v1.fab.mi")?;
    for _ in 0..6 {
        r.skip_option("v1.fab.mi_occ", |r| r.skip(1 + 8 + 8, "InterruptOccurrence"))?;
    }
    r.skip(8, "v1.fab.pi_domains")?;
    r.skip_option("v1.fab.pending_pi", |r| {
        r.skip(8, "token")?;
        skip_pi_dma_request(r)?;
        r.skip_option("committed", skip_pi_dma_request)
    })?;
    r.skip(16, "v1.fab.ai_regs")?;
    r.skip_option("v1.fab.current_ai", |r| {
        r.skip(8 + 8 + 12 + 8 + 8, "PendingAi")
    })?;
    r.skip_option("v1.fab.queued_ai", |r| r.skip(8 + 12, "QueuedAi"))?;
    let _ = r.read_bool("v1.fab.ai_dma_address_carry")?;
    r.skip(8, "v1.fab.next_ai_dma_id")?;
    r.skip(8 * 4, "v1.fab.dpc")?;
    r.skip_option("v1.fab.stalled_dpc", skip_stalled_dpc)?;
    let ret_len = r.read_count("v1.fab.pending_dpc_retirements", MAX_LEGACY_RETIREMENTS, 18)?;
    for _ in 0..ret_len {
        r.skip(16, "token+deadline")?;
        let _ = r.read_u8("completion")?;
        let _ = r.read_bool("redeemed")?;
    }
    r.skip(4, "v1.fab.si_dram_addr")?;
    let _ = r.read_bool("v1.fab.si_dma_error")?;
    r.skip_option("v1.fab.pending_si", |r| match r.read_u8("PendingSi.tag")? {
        0 => r.skip(8 + 1 + 4, "PendingSi::Dma"),
        1 => r.skip(8 + 1, "PendingSi::PifControl"),
        t => Err(LegacyRecoveryError::Damaged(format!(
            "invalid PendingSi tag {t}"
        ))),
    })?;
    r.skip(64, "v1.fab.pif_ram")?;
    let _ = r.read_bool("v1.fab.pif_latch")?;
    r.skip(4096 + 4096 + 8, "v1.fab.rsp_memory")?;
    // sp_mem_addr(2), sp_dram_addr(4), sp_rd_len(4), sp_wr_len(4), sp_status(4), sp_pc(4)
    r.skip(2 + 4 * 5, "v1.fab.sp_regs")?;
    let _ = r.read_bool("v1.fab.sp_semaphore")?;
    r.skip_option("v1.fab.active_sp_dma", |r| r.skip(8 + 1 + 2 + 4 + 4, "PendingSpDma"))?;
    r.skip_option("v1.fab.queued_sp_dma", |r| r.skip(1 + 2 + 4 + 4, "SpDmaRequest"))?;
    r.skip(14 * 4, "v1.fab.vi_registers")?;
    r.skip_option("v1.fab.tv_type", |r| r.skip(1, "TvType"))?;
    r.skip_option("v1.fab.vi_field_interval", |r| r.skip(8, "Cycles"))?;
    r.skip(8, "v1.fab.vi_epoch")?;
    r.skip_option("v1.fab.pending_vi", |r| r.skip(8, "u64"))?;
    r.skip_option("v1.fab.pending_sp", |r| r.skip(8, "u64"))?;
    r.skip_option("v1.fab.pending_dp", |r| r.skip(8, "u64"))?;
    let ev_len = r.read_count("v1.fab.events", MAX_LEGACY_EVENTS, 25)?;
    for _ in 0..ev_len {
        r.skip(16, "event.key")?;
        match r.read_u8("v1.DeviceEvent.tag")? {
            0..=6 | 8 | 9 => r.skip(8, "event.token")?,
            7 => r.skip(12, "SpSignal")?,
            t => {
                return Err(LegacyRecoveryError::Damaged(format!(
                    "invalid v1 DeviceEvent tag {t}"
                )));
            }
        }
    }
    r.skip(8, "v1.fab.next_event_sequence")?;

    let cartridge = read_cartridge_bytes_and_pending_eeprom(r, false)?;
    Ok((paks, cartridge))
}

// ---------------------------------------------------------------------------
// Format 25 front parser (`ea58d5163`)
// ---------------------------------------------------------------------------

fn skip_port_accessory_v25(r: &mut LegacyReader<'_>) -> Result<(), LegacyRecoveryError> {
    let state = r.read_u8("PortAccessory.state")?;
    if state > 5 {
        return Err(LegacyRecoveryError::Damaged(format!(
            "invalid PortState tag {state}"
        )));
    }
    match r.read_u8("AccessoryLink.tag")? {
        0 | 2 => {}
        1 => r.skip(1 + 8, "AccessoryLink::Removed")?,
        3 => {
            let _ = r.read_bool("motor_ready")?;
        }
        t => {
            return Err(LegacyRecoveryError::Damaged(format!(
                "invalid AccessoryLink tag {t}"
            )));
        }
    }
    let _ = r.read_bool("PortAccessory.unlocked")?;
    let _ = r.read_bool("PortAccessory.motor_on")?;
    Ok(())
}

fn parse_v25_front(
    r: &mut LegacyReader<'_>,
) -> Result<(Vec<RecoveredLegacyPak>, CartridgeRecovery), LegacyRecoveryError> {
    // 1. SavedRunner (v25)
    r.skip(SAVED_TLB_BYTES, "v25.cpu.tlb")?;
    r.skip(32 * 8 + 8 + 8 + 32 * 8, "v25.cpu.gprs_hi_lo_fgrs")?;
    let _ = r.read_bool("v25.cpu.fpu_cond")?;
    r.skip(4, "v25.cpu.fcsr")?;
    let _ = r.read_bool("v25.cpu.ll_bit")?;
    r.skip(8, "v25.cpu.cop0_count+compare")?;
    r.skip_option("v25.cpu.cop0_count_write", |r| r.skip(4, "u32"))?;
    r.skip_option("v25.cpu.cop0_compare_write", |r| r.skip(4, "u32"))?;
    let _ = r.read_bool("v25.cpu.cop0_cond")?;
    // cop0_status(4), cause(4), epc(8), error_epc(8), badvaddr(8), context(8), xcontext(8),
    // index(4), entry_lo0(4), entry_lo1(4), page_mask(4), wired(4), entry_hi(8),
    // random_phase(4), watch_lo(4), watch_hi(4), config(4), tag_lo(4),
    // ll_addr(4), perr(4), write_latch(8), cop2_latch(8)
    r.skip(
        4 * 2 + 8 * 5 + 4 * 5 + 8 + 4 * 7 + 8 * 2,
        "v25.cpu.cop0_tail",
    )?;
    r.skip_option("v25.cpu.wide_pc", |r| r.skip(8, "u64"))?;
    r.skip(4, "v25.cpu.os_interrupt_mask")?;
    r.skip_option("v25.cpu.thread_return_pc", |r| r.skip(4, "u32"))?;
    r.skip(4, "v25.runner.pc")?;
    r.skip_option("v25.runner.shared_tlb", |r| {
        r.skip(SAVED_TLB_BYTES, "SavedTlb")
    })?;
    let clock_len = r.read_count("v25.runner.clock", 256, 1)?;
    r.skip(clock_len, "v25.runner.clock")?;
    let icache_len = r.read_count("v25.runner.icache_tags", MAX_ICACHE_TAGS, 4)?;
    r.skip(icache_len * 4, "v25.runner.icache_tags")?;
    let dcache_len = r.read_count("v25.runner.dcache_tags", MAX_DCACHE_TAGS, 4)?;
    r.skip(dcache_len * 4, "v25.runner.dcache_tags")?;
    r.skip_option("v25.runner.predecessor", |r| r.skip(4, "u32"))?;
    r.skip_option("v25.runner.exact_caches", |r| {
        for what in ["data_tags", "data_words", "code_words"] {
            let n = r.read_count(what, MAX_EXACT_CACHE_WORDS, 4)?;
            r.skip(n * 4, what)?;
        }
        Ok(())
    })?;

    // 2. ExecutorState (v25)
    r.skip_option("v25.exec.continuing", |r| r.skip(4, "u32"))?;
    let _ = r.read_bool("v25.exec.continuing_interrupts_masked")?;
    r.skip_option("v25.exec.last_resumed_thread", |r| r.skip(4, "u32"))?;
    r.skip(8 + 8 + 4 + 1 + 4, "v25.exec.clocks")?;
    let _ = r.read_bool("v25.exec.cp0_timer_pending")?;
    r.skip(4, "v25.exec.thread")?;
    r.skip(1, "v25.exec.rcp_interrupt_mask")?;
    skip_vi_state(r)?;
    r.skip_option("v25.exec.retrace", |r| r.skip(16, "(u64,u64)"))?;
    for _ in 0..4 {
        skip_port_accessory_v25(r)?;
    }
    let paks = read_controller_paks(r)?;

    // 3. DeviceFabricState (v25)
    r.skip(8 + 4 + 4 + 4, "v25.fab.now_pi")?;
    r.skip_option("v25.fab.cart_write", |r| r.skip(12, "(u32,u64)"))?;
    r.skip(8, "v25.fab.mi")?;
    for _ in 0..6 {
        r.skip_option("v25.fab.mi_occ", |r| r.skip(1 + 8 + 8, "InterruptOccurrence"))?;
    }
    r.skip(8, "v25.fab.pi_domains")?;
    r.skip_option("v25.fab.pending_pi", |r| {
        r.skip(8, "token")?;
        skip_pi_dma_request(r)?;
        match r.read_u8("PiBytes.tag")? {
            0 | 1 => Ok(()),
            // PiBlockProgress { started_at(8), completes_at(8), timing(4), landed(4) }
            2 => r.skip(8 + 8 + 4 + 4, "PiBlockProgress"),
            t => Err(LegacyRecoveryError::Damaged(format!(
                "invalid PiBytes tag {t}"
            ))),
        }
    })?;
    r.skip(8, "v25.fab.completed_rom_to_rdram_dmas")?;
    r.skip(16, "v25.fab.ai_regs")?;
    r.skip_option("v25.fab.current_ai", |r| {
        r.skip_option("paused_remaining", |r| r.skip(4, "u32"))?;
        r.skip(8 + 8 + 12 + 8 + 8, "PendingAi")
    })?;
    r.skip_option("v25.fab.queued_ai", |r| r.skip(8 + 12, "QueuedAi"))?;
    let _ = r.read_bool("v25.fab.ai_dma_address_carry")?;
    r.skip(8, "v25.fab.next_ai_dma_id")?;
    r.skip(8 * 4, "v25.fab.dpc")?;
    r.skip_option("v25.fab.stalled_dpc", skip_stalled_dpc)?;
    let ret_len = r.read_count("v25.fab.pending_dpc_retirements", MAX_LEGACY_RETIREMENTS, 18)?;
    for _ in 0..ret_len {
        r.skip(16, "token+deadline")?;
        let _ = r.read_u8("completion")?;
        let _ = r.read_bool("redeemed")?;
    }
    let pub_len = r.read_count("v25.fab.pending_dpc_publications", MAX_LEGACY_RETIREMENTS, 29)?;
    for _ in 0..pub_len {
        r.skip(8 + 8 + 4 + 8, "PendingDpcPublication")?;
        let _ = r.read_bool("redeemed")?;
    }
    r.skip(4, "v25.fab.si_dram_addr")?;
    // DiagnosticRegisters { ibist(4), tbist(4), span_test(1), span_addr(1), spans([u32;128]=512), line_addr(1), lines([u32;128]=512) }
    r.skip(8, "v25.fab.diag.ibist+tbist")?;
    let _ = r.read_bool("v25.fab.diag.span_test")?;
    r.skip(1 + 512 + 1 + 512, "v25.fab.diag.arrays")?;
    r.skip(2 + 4, "v25.fab.si_word_addr+data")?;
    let _ = r.read_bool("v25.fab.si_dma_error")?;
    r.skip_option("v25.fab.pending_si", |r| match r.read_u8("PendingSi.tag")? {
        0 => {
            r.skip(8 + 1 + 4, "PendingSi::Dma")?;
            r.skip_option("staged_write", |r| r.skip(64, "[u8;64]"))
        }
        1 => r.skip(8 + 1, "PendingSi::PifControl"),
        t => Err(LegacyRecoveryError::Damaged(format!(
            "invalid PendingSi tag {t}"
        ))),
    })?;
    r.skip(64, "v25.fab.pif_ram")?;
    let _ = r.read_bool("v25.fab.pif_latch")?;
    r.skip(4096 + 4096 + 8, "v25.fab.rsp_memory")?;
    // sp_mem_addr(2), sp_dram_addr(4), sp_dma_readback(2+4+4=10), sp_status(4), sp_pc(4)
    r.skip(2 + 4 + 10 + 4 + 4, "v25.fab.sp_regs")?;
    let _ = r.read_bool("v25.fab.sp_semaphore")?;
    r.skip_option("v25.fab.active_sp_dma", |r| r.skip(8 + 1 + 2 + 4 + 4, "PendingSpDma"))?;
    r.skip_option("v25.fab.queued_sp_dma", |r| r.skip(1 + 2 + 4 + 4, "SpDmaRequest"))?;
    r.skip(14 * 4, "v25.fab.vi_registers")?;
    r.skip_option("v25.fab.tv_type", |r| r.skip(1, "TvType"))?;
    r.skip_option("v25.fab.vi_field_interval", |r| r.skip(8, "Cycles"))?;
    r.skip(8, "v25.fab.vi_epoch")?;
    r.skip_option("v25.fab.pending_vi", |r| r.skip(8, "u64"))?;
    r.skip_option("v25.fab.pending_sp", |r| r.skip(8, "u64"))?;
    match r.read_u8("v25.fab.sp_yield_response")? {
        0 => {}
        1 => r.skip(8, "FinishEarly.delay_cycles")?,
        t => {
            return Err(LegacyRecoveryError::Damaged(format!(
                "invalid SpYieldResponse tag {t}"
            )));
        }
    }
    r.skip_option("v25.fab.sp_full_sync", |r| r.skip(8, "u64"))?;
    r.skip_option("v25.fab.pending_dp", |r| r.skip(8, "u64"))?;
    let ev_len = r.read_count("v25.fab.events", MAX_LEGACY_EVENTS, 25)?;
    for _ in 0..ev_len {
        r.skip(16, "event.key")?;
        match r.read_u8("v25.DeviceEvent.tag")? {
            0..=5 | 8 | 9 => r.skip(8, "event.token")?,
            6 => {
                r.skip(8, "Sp.token")?;
                let _ = r.read_bool("Sp.raw_break")?;
            }
            7 => r.skip(12, "SpSignal")?,
            10 => r.skip(12, "DpcPublish")?,
            t => {
                return Err(LegacyRecoveryError::Damaged(format!(
                    "invalid v25 DeviceEvent tag {t}"
                )));
            }
        }
    }
    r.skip(8, "v25.fab.next_event_sequence")?;

    let cartridge = read_cartridge_bytes_and_pending_eeprom(r, true)?;
    Ok((paks, cartridge))
}
