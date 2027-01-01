//! Clean-room RFC 8878 Zstandard streaming decoder and safe POSIX ustar/PAX
//! tar extractor for layered Native AOT packs (zero external dependencies,
//! zero `unsafe`).
//!
//! Security invariants enforced on every archive:
//! - Hard streaming uncompressed byte cap (`max_uncompressed_bytes`) and file
//!   count cap (`max_file_count`) enforced incrementally before writing to disk.
//! - Cooperative cancellation (`AtomicBool`) checked on every block and entry.
//! - Strict entry-type allowlist: regular files (`0`/`\0`), directories (`5`),
//!   and POSIX/GNU path/size metadata headers (`x`, `g`, `L`). Symlinks,
//!   hardlinks, devices, FIFOs, and unknown types fail closed immediately.
//! - Strict path containment: rejects empty paths, NULs, leading `/`,
//!   backslashes `\`, `..`, Windows drive letters (`C:`), mid-path `:`,
//!   control characters, and duplicate file paths.
//! - Optional RFC 8878 XXH64 content checksum verified when present.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Maximum Zstandard window size admitted for pack archives (128 MiB per RFC 8878).
const MAX_ZSTD_WINDOW_BYTES: usize = 128 * 1024 * 1024;
/// Maximum single Zstandard block decompressed size (128 KiB per RFC 8878).
const MAX_ZSTD_BLOCK_BYTES: usize = 128 * 1024;
/// Maximum skippable frame payload tolerated in a Zstandard stream (1 MiB).
const MAX_SKIPPABLE_FRAME_BYTES: u32 = 1024 * 1024;
/// Maximum PAX/GNU extended metadata payload size (64 KiB).
const MAX_TAR_META_BYTES: usize = 64 * 1024;

const ZSTD_MAGIC: u32 = 0xFD2F_B528;
const ZSTD_SKIPPABLE_MIN: u32 = 0x184D_2A50;
const ZSTD_SKIPPABLE_MAX: u32 = 0x184D_2A5F;

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error("extraction cancelled")]
    Cancelled,
    #[error("invalid Zstandard archive: {0}")]
    InvalidZstd(String),
    #[error("Zstandard content checksum mismatch")]
    ChecksumMismatch,
    #[error("invalid tar archive: {0}")]
    InvalidTar(String),
    #[error("disallowed archive entry type ({kind}) for {path:?}")]
    DisallowedEntryType { kind: String, path: String },
    #[error("unsafe archive entry path {path:?}: {reason}")]
    UnsafePath { path: String, reason: String },
    #[error("duplicate archive entry path {path:?}")]
    DuplicatePath { path: String },
    #[error("archive uncompressed size exceeds limit of {limit} bytes")]
    UncompressedSizeOverflow { limit: u64 },
    #[error("archive file count exceeds limit of {limit}")]
    FileCountOverflow { limit: u64 },
    #[error("filesystem error during extraction: {0}")]
    Io(#[from] io::Error),
}

/// Summary returned after safely extracting a `.tar.zst` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractStats {
    pub files_extracted: u64,
    pub dirs_created: u64,
    pub file_bytes_extracted: u64,
    pub tar_bytes_decoded: u64,
}

/// Safely decompress and extract a `.tar.zst` archive from `reader` into
/// `dest_dir` with strict security validation, hard uncompressed-size and
/// file-count caps, and cooperative cancellation.
#[cfg_attr(not(test), allow(dead_code))]
pub fn extract_tar_zst_safely<R: Read>(
    reader: R,
    dest_dir: &Path,
    max_uncompressed_bytes: u64,
    max_file_count: u64,
    cancel: &AtomicBool,
) -> Result<ExtractStats, ArchiveError> {
    extract_tar_zst_safely_with_prefix(
        reader,
        dest_dir,
        None,
        max_uncompressed_bytes,
        max_file_count,
        cancel,
    )
}

/// Safely decompress and extract a `.tar.zst` archive from `reader` into
/// `dest_dir`. When `required_prefix` is `Some(prefix)` (e.g.
/// `"aot-engine/<rev>"` or `"toolchains/rustc-1.100.0-<triple>"`), every
/// regular file must reside strictly under `<prefix>/` and every directory
/// entry must be `<prefix>`, an ancestor of `<prefix>`, or under `<prefix>/`.
pub fn extract_tar_zst_safely_with_prefix<R: Read>(
    reader: R,
    dest_dir: &Path,
    required_prefix: Option<&str>,
    max_uncompressed_bytes: u64,
    max_file_count: u64,
    cancel: &AtomicBool,
) -> Result<ExtractStats, ArchiveError> {
    if cancel.load(Ordering::Acquire) {
        return Err(ArchiveError::Cancelled);
    }
    let normalized_prefix = match required_prefix {
        Some(raw) => Some(validate_tar_entry_path(raw, true)?.0),
        None => None,
    };
    fs::create_dir_all(dest_dir)?;

    // Bound total decompressed tar stream (payload + 512-byte headers/padding/PAX)
    // so a Zstd zero-padding bomb fails immediately inside the decompressor.
    let tar_overhead = max_file_count
        .saturating_add(64)
        .saturating_mul(4096)
        .saturating_add(64 * 1024);
    let max_tar_stream_bytes = max_uncompressed_bytes.saturating_add(tar_overhead);

    let mut extractor = SafeTarSink::new(
        dest_dir,
        normalized_prefix.as_deref(),
        max_uncompressed_bytes,
        max_file_count,
        cancel,
    );
    let tar_bytes_decoded =
        decode_zstd_stream(reader, max_tar_stream_bytes, cancel, &mut |chunk| {
            extractor.push(chunk)
        })?;
    extractor.finish(tar_bytes_decoded)
}

/// Decompress a Zstandard stream (one or more frames) into `on_output`,
/// enforcing a hard `max_output_bytes` cap and cooperative cancellation.
pub fn decode_zstd_stream<R, F>(
    mut reader: R,
    max_output_bytes: u64,
    cancel: &AtomicBool,
    on_output: &mut F,
) -> Result<u64, ArchiveError>
where
    R: Read,
    F: FnMut(&[u8]) -> Result<(), ArchiveError>,
{
    let mut total_out = 0u64;
    let mut saw_frame = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ArchiveError::Cancelled);
        }
        let Some(magic) = read_u32_le_opt(&mut reader)? else {
            break;
        };
        if (ZSTD_SKIPPABLE_MIN..=ZSTD_SKIPPABLE_MAX).contains(&magic) {
            let skip_len = read_u32_le(&mut reader)?;
            if skip_len > MAX_SKIPPABLE_FRAME_BYTES {
                return Err(ArchiveError::InvalidZstd(format!(
                    "skippable frame size {skip_len} exceeds limit"
                )));
            }
            skip_exact(&mut reader, skip_len as u64, cancel)?;
            saw_frame = true;
            continue;
        }
        if magic != ZSTD_MAGIC {
            return Err(ArchiveError::InvalidZstd(format!(
                "invalid magic 0x{magic:08x}"
            )));
        }
        saw_frame = true;
        let frame_out = decode_zstd_frame(
            &mut reader,
            max_output_bytes.saturating_sub(total_out),
            cancel,
            on_output,
        )?;
        total_out = total_out.saturating_add(frame_out);
    }

    if !saw_frame {
        return Err(ArchiveError::InvalidZstd("empty stream".to_owned()));
    }
    Ok(total_out)
}

fn read_u8<R: Read>(r: &mut R) -> Result<u8, ArchiveError> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            ArchiveError::InvalidZstd("unexpected EOF".to_owned())
        } else {
            ArchiveError::Io(e)
        }
    })?;
    Ok(b[0])
}

fn read_exact_zstd<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<(), ArchiveError> {
    r.read_exact(buf).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            ArchiveError::InvalidZstd("unexpected EOF".to_owned())
        } else {
            ArchiveError::Io(e)
        }
    })
}

fn read_u32_le<R: Read>(r: &mut R) -> Result<u32, ArchiveError> {
    let mut b = [0u8; 4];
    read_exact_zstd(r, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u32_le_opt<R: Read>(r: &mut R) -> Result<Option<u32>, ArchiveError> {
    let mut b = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        match r.read(&mut b[filled..])? {
            0 => {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(ArchiveError::InvalidZstd(
                    "truncated frame magic at end of stream".to_owned(),
                ));
            }
            n => filled += n,
        }
    }
    Ok(Some(u32::from_le_bytes(b)))
}

fn skip_exact<R: Read>(r: &mut R, mut remaining: u64, cancel: &AtomicBool) -> Result<(), ArchiveError> {
    let mut buf = [0u8; 4096];
    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(ArchiveError::Cancelled);
        }
        let want = (remaining as usize).min(buf.len());
        read_exact_zstd(r, &mut buf[..want])?;
        remaining -= want as u64;
    }
    Ok(())
}

/// Sliding window ring/linear buffer for Zstandard back-references.
struct HistoryWindow {
    cap: usize,
    buf: Vec<u8>,
}

impl HistoryWindow {
    fn new(window_size: usize) -> Self {
        let cap = window_size.clamp(1, MAX_ZSTD_WINDOW_BYTES);
        Self {
            cap,
            buf: Vec::new(),
        }
    }

    fn push_slice(&mut self, data: &[u8]) {
        if data.len() >= self.cap {
            self.buf.clear();
            self.buf.extend_from_slice(&data[data.len() - self.cap..]);
            return;
        }
        let new_len = self.buf.len() + data.len();
        if new_len > self.cap * 2 {
            // Compact once buffer grows past 2x window so amortized cost is O(1).
            let keep = self.cap.saturating_sub(data.len());
            let start = self.buf.len().saturating_sub(keep);
            self.buf.drain(..start);
        }
        self.buf.extend_from_slice(data);
    }

    fn copy_match(&mut self, offset: usize, len: usize, out: &mut Vec<u8>) -> Result<(), ArchiveError> {
        if offset == 0 || offset > self.buf.len() || offset > self.cap {
            return Err(ArchiveError::InvalidZstd(format!(
                "match offset {offset} out of window bounds (have {}, cap {})",
                self.buf.len(),
                self.cap
            )));
        }
        if offset >= len {
            let start = self.buf.len() - offset;
            let slice_end = start + len;
            out.reserve(len);
            let old_out = out.len();
            out.extend_from_slice(&self.buf[start..slice_end]);
            self.push_slice(&out[old_out..]);
        } else {
            // Overlapping match: repeat byte-by-byte from the newly appended tail.
            out.reserve(len);
            for _ in 0..len {
                let b = self.buf[self.buf.len() - offset];
                out.push(b);
                self.buf.push(b);
            }
            if self.buf.len() > self.cap * 2 {
                let start = self.buf.len() - self.cap;
                self.buf.drain(..start);
            }
        }
        Ok(())
    }
}

fn decode_zstd_frame<R, F>(
    reader: &mut R,
    max_frame_bytes: u64,
    cancel: &AtomicBool,
    on_output: &mut F,
) -> Result<u64, ArchiveError>
where
    R: Read,
    F: FnMut(&[u8]) -> Result<(), ArchiveError>,
{
    let fhd = read_u8(reader)?;
    let fcs_flag = (fhd >> 6) & 3;
    let single_segment = (fhd >> 5) & 1 != 0;
    let reserved_bit = (fhd >> 3) & 1;
    let has_checksum = (fhd >> 2) & 1 != 0;
    let dict_id_flag = fhd & 3;

    if reserved_bit != 0 {
        return Err(ArchiveError::InvalidZstd(
            "non-zero reserved bit in frame header".to_owned(),
        ));
    }
    if dict_id_flag != 0 {
        return Err(ArchiveError::InvalidZstd(
            "external Zstandard dictionaries are not supported".to_owned(),
        ));
    }

    let window_size_u64 = if !single_segment {
        let wd = read_u8(reader)?;
        let exponent = (wd >> 3) as u32;
        let mantissa = (wd & 7) as u64;
        let base = 1u64 << (10 + exponent);
        base.saturating_add((base / 8).saturating_mul(mantissa))
    } else {
        0
    };

    let fcs: Option<u64> = match (fcs_flag, single_segment) {
        (0, false) => None,
        (0, true) => Some(u64::from(read_u8(reader)?)),
        (1, _) => {
            let mut b = [0u8; 2];
            read_exact_zstd(reader, &mut b)?;
            Some(u64::from(u16::from_le_bytes(b)) + 256)
        }
        (2, _) => {
            let mut b = [0u8; 4];
            read_exact_zstd(reader, &mut b)?;
            Some(u64::from(u32::from_le_bytes(b)))
        }
        (3, _) => {
            let mut b = [0u8; 8];
            read_exact_zstd(reader, &mut b)?;
            Some(u64::from_le_bytes(b))
        }
        _ => unreachable!(),
    };

    if let Some(expected_len) = fcs {
        if expected_len > max_frame_bytes {
            return Err(ArchiveError::UncompressedSizeOverflow {
                limit: max_frame_bytes,
            });
        }
    }

    let effective_window = if single_segment {
        fcs.unwrap_or(0)
    } else {
        window_size_u64
    };
    if effective_window > MAX_ZSTD_WINDOW_BYTES as u64 {
        return Err(ArchiveError::InvalidZstd(format!(
            "window size {effective_window} exceeds maximum {MAX_ZSTD_WINDOW_BYTES}"
        )));
    }
    let window_size = effective_window as usize;
    let block_max = if window_size == 0 {
        MAX_ZSTD_BLOCK_BYTES
    } else {
        window_size.min(MAX_ZSTD_BLOCK_BYTES)
    };

    let mut history = HistoryWindow::new(window_size.max(1));
    let mut huff_table: Option<HuffmanTable> = None;
    let mut ll_table: Option<FseTable> = None;
    let mut of_table: Option<FseTable> = None;
    let mut ml_table: Option<FseTable> = None;
    let mut rep_offsets: [usize; 3] = [1, 4, 8];
    let mut hasher = has_checksum.then(Xxh64::new);

    let mut frame_total = 0u64;
    let mut block_in = Vec::new();
    let mut block_out = Vec::new();

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ArchiveError::Cancelled);
        }
        let mut hdr = [0u8; 3];
        read_exact_zstd(reader, &mut hdr)?;
        let header_val =
            u32::from(hdr[0]) | (u32::from(hdr[1]) << 8) | (u32::from(hdr[2]) << 16);
        let last_block = (header_val & 1) != 0;
        let block_type = (header_val >> 1) & 3;
        let block_size = (header_val >> 3) as usize;

        block_out.clear();
        match block_type {
            0 => {
                // Raw block
                if block_size > block_max {
                    return Err(ArchiveError::InvalidZstd(format!(
                        "raw block size {block_size} exceeds block max {block_max}"
                    )));
                }
                if frame_total.saturating_add(block_size as u64) > max_frame_bytes {
                    return Err(ArchiveError::UncompressedSizeOverflow {
                        limit: max_frame_bytes,
                    });
                }
                block_out.resize(block_size, 0);
                read_exact_zstd(reader, &mut block_out)?;
                history.push_slice(&block_out);
            }
            1 => {
                // RLE block
                if block_size > block_max {
                    return Err(ArchiveError::InvalidZstd(format!(
                        "RLE block size {block_size} exceeds block max {block_max}"
                    )));
                }
                if frame_total.saturating_add(block_size as u64) > max_frame_bytes {
                    return Err(ArchiveError::UncompressedSizeOverflow {
                        limit: max_frame_bytes,
                    });
                }
                let byte = read_u8(reader)?;
                block_out.resize(block_size, byte);
                history.push_slice(&block_out);
            }
            2 => {
                // Compressed block
                if block_size > block_max {
                    return Err(ArchiveError::InvalidZstd(format!(
                        "compressed block size {block_size} exceeds block max {block_max}"
                    )));
                }
                block_in.resize(block_size, 0);
                read_exact_zstd(reader, &mut block_in)?;
                let remaining = max_frame_bytes.saturating_sub(frame_total);
                decode_compressed_block(
                    &block_in,
                    block_max.min(remaining.min(MAX_ZSTD_BLOCK_BYTES as u64) as usize),
                    &mut history,
                    &mut huff_table,
                    &mut ll_table,
                    &mut of_table,
                    &mut ml_table,
                    &mut rep_offsets,
                    &mut block_out,
                )?;
            }
            _ => {
                return Err(ArchiveError::InvalidZstd(
                    "reserved block type 3".to_owned(),
                ));
            }
        }

        frame_total = frame_total.saturating_add(block_out.len() as u64);
        if frame_total > max_frame_bytes {
            return Err(ArchiveError::UncompressedSizeOverflow {
                limit: max_frame_bytes,
            });
        }
        if let Some(ref mut h) = hasher {
            h.update(&block_out);
        }
        if !block_out.is_empty() {
            on_output(&block_out)?;
        }
        if last_block {
            break;
        }
    }

    if let Some(expected_len) = fcs {
        if frame_total != expected_len {
            return Err(ArchiveError::InvalidZstd(format!(
                "frame content size mismatch: decoded {frame_total}, header declared {expected_len}"
            )));
        }
    }
    if let Some(h) = hasher {
        let expected_sum = read_u32_le(reader)?;
        let actual_sum = (h.finish() & 0xFFFF_FFFF) as u32;
        if actual_sum != expected_sum {
            return Err(ArchiveError::ChecksumMismatch);
        }
    }
    Ok(frame_total)
}

#[allow(clippy::too_many_arguments)]
fn decode_compressed_block(
    input: &[u8],
    max_block_out: usize,
    history: &mut HistoryWindow,
    huff_table: &mut Option<HuffmanTable>,
    ll_table: &mut Option<FseTable>,
    of_table: &mut Option<FseTable>,
    ml_table: &mut Option<FseTable>,
    rep_offsets: &mut [usize; 3],
    out: &mut Vec<u8>,
) -> Result<(), ArchiveError> {
    let (literals, seq_input) = decode_literals_section(input, huff_table)?;
    if seq_input.is_empty() {
        return Err(ArchiveError::InvalidZstd(
            "compressed block missing sequences section".to_owned(),
        ));
    }

    let (num_sequences, mut pos) = parse_num_sequences(seq_input)?;
    if num_sequences == 0 {
        if pos != seq_input.len() {
            return Err(ArchiveError::InvalidZstd(
                "trailing bytes after 0-sequence block".to_owned(),
            ));
        }
        if literals.len() > max_block_out {
            return Err(ArchiveError::UncompressedSizeOverflow {
                limit: max_block_out as u64,
            });
        }
        out.extend_from_slice(&literals);
        history.push_slice(&literals);
        return Ok(());
    }

    if pos >= seq_input.len() {
        return Err(ArchiveError::InvalidZstd(
            "missing sequence compression modes byte".to_owned(),
        ));
    }
    let modes = seq_input[pos];
    pos += 1;
    if (modes & 0x03) != 0 {
        return Err(ArchiveError::InvalidZstd(
            "non-zero reserved bits in sequence modes byte".to_owned(),
        ));
    }
    let ll_mode = (modes >> 6) & 3;
    let of_mode = (modes >> 4) & 3;
    let ml_mode = (modes >> 2) & 3;

    let ll = load_sequence_table(
        ll_mode,
        seq_input,
        &mut pos,
        ll_table,
        &LL_DEFAULT_DIST,
        LL_DEFAULT_LOG,
        35,
        9,
    )?;
    let of = load_sequence_table(
        of_mode,
        seq_input,
        &mut pos,
        of_table,
        &OF_DEFAULT_DIST,
        OF_DEFAULT_LOG,
        31,
        8,
    )?;
    let ml = load_sequence_table(
        ml_mode,
        seq_input,
        &mut pos,
        ml_table,
        &ML_DEFAULT_DIST,
        ML_DEFAULT_LOG,
        52,
        9,
    )?;

    let mut bits = ReverseBitReader::new(&seq_input[pos..])?;
    let mut ll_state = bits.read_bits(ll.accuracy_log)? as usize;
    let mut of_state = bits.read_bits(of.accuracy_log)? as usize;
    let mut ml_state = bits.read_bits(ml.accuracy_log)? as usize;

    let mut lit_cursor = 0usize;
    for seq_idx in 0..num_sequences {
        let ll_entry = ll.entry(ll_state)?;
        let of_entry = of.entry(of_state)?;
        let ml_entry = ml.entry(ml_state)?;

        let of_code = of_entry.symbol;
        let ml_code = ml_entry.symbol;
        let ll_code = ll_entry.symbol;
        if of_code > 31 || ml_code > 52 || ll_code > 35 {
            return Err(ArchiveError::InvalidZstd(format!(
                "sequence code out of range (ll={ll_code}, of={of_code}, ml={ml_code})"
            )));
        }

        // RFC 8878 section 3.1.1.3.2.1.2: read extra bits in order OF, ML, LL.
        let of_extra = bits.read_bits(of_code)?;
        let offset_val = (1usize << of_code) + (of_extra as usize);

        let (ml_base, ml_bits) = ML_TABLE[ml_code as usize];
        let match_len = ml_base + (bits.read_bits(ml_bits)? as usize);

        let (ll_base, ll_bits) = LL_TABLE[ll_code as usize];
        let lit_len = ll_base + (bits.read_bits(ll_bits)? as usize);

        if seq_idx + 1 < num_sequences {
            // Update FSE states in order LL, ML, OF.
            let ll_add = bits.read_bits(ll_entry.num_bits)? as usize;
            let ml_add = bits.read_bits(ml_entry.num_bits)? as usize;
            let of_add = bits.read_bits(of_entry.num_bits)? as usize;
            ll_state = ll_entry.baseline + ll_add;
            ml_state = ml_entry.baseline + ml_add;
            of_state = of_entry.baseline + of_add;
        }

        if lit_cursor.saturating_add(lit_len) > literals.len() {
            return Err(ArchiveError::InvalidZstd(
                "sequence literal length exceeds literals buffer".to_owned(),
            ));
        }
        let next_out_len = out
            .len()
            .saturating_add(lit_len)
            .saturating_add(match_len);
        if next_out_len > max_block_out {
            return Err(ArchiveError::UncompressedSizeOverflow {
                limit: max_block_out as u64,
            });
        }

        if lit_len > 0 {
            let slice = &literals[lit_cursor..lit_cursor + lit_len];
            out.extend_from_slice(slice);
            history.push_slice(slice);
            lit_cursor += lit_len;
        }

        // Repeat offset update (RFC 8878 section 3.1.1.5).
        let offset = resolve_repeat_offset(offset_val, lit_len, rep_offsets)?;
        history.copy_match(offset, match_len, out)?;
    }

    if bits.bits_remaining() != 0 {
        return Err(ArchiveError::InvalidZstd(format!(
            "unconsumed {} bits in sequences bitstream",
            bits.bits_remaining()
        )));
    }

    let trailing = &literals[lit_cursor..];
    if out.len().saturating_add(trailing.len()) > max_block_out {
        return Err(ArchiveError::UncompressedSizeOverflow {
            limit: max_block_out as u64,
        });
    }
    if !trailing.is_empty() {
        out.extend_from_slice(trailing);
        history.push_slice(trailing);
    }
    Ok(())
}

fn resolve_repeat_offset(
    offset_val: usize,
    lit_len: usize,
    rep: &mut [usize; 3],
) -> Result<usize, ArchiveError> {
    if offset_val > 3 {
        let offset = offset_val - 3;
        rep[2] = rep[1];
        rep[1] = rep[0];
        rep[0] = offset;
        return Ok(offset);
    }
    if lit_len == 0 {
        match offset_val {
            1 => {
                let offset = rep[1];
                rep[1] = rep[0];
                rep[0] = offset;
                Ok(offset)
            }
            2 => {
                let offset = rep[2];
                rep[2] = rep[1];
                rep[1] = rep[0];
                rep[0] = offset;
                Ok(offset)
            }
            3 => {
                let offset = rep[0].checked_sub(1).ok_or_else(|| {
                    ArchiveError::InvalidZstd("repeat offset underflow".to_owned())
                })?;
                if offset == 0 {
                    return Err(ArchiveError::InvalidZstd("zero repeat offset".to_owned()));
                }
                rep[2] = rep[1];
                rep[1] = rep[0];
                rep[0] = offset;
                Ok(offset)
            }
            _ => unreachable!(),
        }
    } else {
        match offset_val {
            1 => Ok(rep[0]),
            2 => {
                let offset = rep[1];
                rep[1] = rep[0];
                rep[0] = offset;
                Ok(offset)
            }
            3 => {
                let offset = rep[2];
                rep[2] = rep[1];
                rep[1] = rep[0];
                rep[0] = offset;
                Ok(offset)
            }
            _ => unreachable!(),
        }
    }
}

fn parse_num_sequences(data: &[u8]) -> Result<(usize, usize), ArchiveError> {
    let b0 = *data
        .first()
        .ok_or_else(|| ArchiveError::InvalidZstd("missing sequence count".to_owned()))?;
    if b0 == 0 {
        Ok((0, 1))
    } else if b0 < 128 {
        Ok((b0 as usize, 1))
    } else if b0 < 255 {
        let b1 = *data
            .get(1)
            .ok_or_else(|| ArchiveError::InvalidZstd("truncated 2-byte sequence count".to_owned()))?;
        Ok(((((b0 as usize) - 128) << 8) + (b1 as usize), 2))
    } else {
        if data.len() < 3 {
            return Err(ArchiveError::InvalidZstd(
                "truncated 3-byte sequence count".to_owned(),
            ));
        }
        let n = (data[1] as usize) + ((data[2] as usize) << 8) + 0x7F00;
        Ok((n, 3))
    }
}

fn decode_literals_section<'a>(
    input: &'a [u8],
    huff_slot: &mut Option<HuffmanTable>,
) -> Result<(Vec<u8>, &'a [u8]), ArchiveError> {
    let b0 = *input
        .first()
        .ok_or_else(|| ArchiveError::InvalidZstd("empty compressed block".to_owned()))?;
    let lit_type = b0 & 3;
    let size_format = (b0 >> 2) & 3;

    match lit_type {
        0 | 1 => {
            // Raw or RLE literals
            let (regen_size, hdr_len) = match size_format {
                0 | 2 => ((b0 >> 3) as usize, 1),
                1 => {
                    let b1 = *input.get(1).ok_or_else(|| {
                        ArchiveError::InvalidZstd("truncated literals header".to_owned())
                    })?;
                    (((b0 >> 4) as usize) | ((b1 as usize) << 4), 2)
                }
                3 => {
                    if input.len() < 3 {
                        return Err(ArchiveError::InvalidZstd(
                            "truncated 3-byte literals header".to_owned(),
                        ));
                    }
                    (
                        ((b0 >> 4) as usize)
                            | ((input[1] as usize) << 4)
                            | ((input[2] as usize) << 12),
                        3,
                    )
                }
                _ => unreachable!(),
            };
            if regen_size > MAX_ZSTD_BLOCK_BYTES {
                return Err(ArchiveError::InvalidZstd(format!(
                    "literals size {regen_size} exceeds block maximum"
                )));
            }
            if lit_type == 0 {
                let end = hdr_len + regen_size;
                if end > input.len() {
                    return Err(ArchiveError::InvalidZstd(
                        "raw literals truncated".to_owned(),
                    ));
                }
                Ok((input[hdr_len..end].to_vec(), &input[end..]))
            } else {
                let byte = *input.get(hdr_len).ok_or_else(|| {
                    ArchiveError::InvalidZstd("RLE literal byte missing".to_owned())
                })?;
                Ok((vec![byte; regen_size], &input[hdr_len + 1..]))
            }
        }
        2 | 3 => {
            // Compressed or Treeless Huffman literals
            let (streams, regen_size, comp_size, hdr_len) = match size_format {
                0 => {
                    if input.len() < 3 {
                        return Err(ArchiveError::InvalidZstd(
                            "truncated compressed literals header".to_owned(),
                        ));
                    }
                    let v = (u32::from(b0)
                        | (u32::from(input[1]) << 8)
                        | (u32::from(input[2]) << 16))
                        >> 4;
                    (1usize, (v & 0x3FF) as usize, ((v >> 10) & 0x3FF) as usize, 3)
                }
                1 => {
                    if input.len() < 3 {
                        return Err(ArchiveError::InvalidZstd(
                            "truncated compressed literals header".to_owned(),
                        ));
                    }
                    let v = (u32::from(b0)
                        | (u32::from(input[1]) << 8)
                        | (u32::from(input[2]) << 16))
                        >> 4;
                    (4usize, (v & 0x3FF) as usize, ((v >> 10) & 0x3FF) as usize, 3)
                }
                2 => {
                    if input.len() < 4 {
                        return Err(ArchiveError::InvalidZstd(
                            "truncated compressed literals header".to_owned(),
                        ));
                    }
                    let v = u32::from_le_bytes([b0, input[1], input[2], input[3]]) >> 4;
                    (
                        4usize,
                        (v & 0x3FFF) as usize,
                        ((v >> 14) & 0x3FFF) as usize,
                        4,
                    )
                }
                3 => {
                    if input.len() < 5 {
                        return Err(ArchiveError::InvalidZstd(
                            "truncated compressed literals header".to_owned(),
                        ));
                    }
                    let v = (u64::from(b0)
                        | (u64::from(input[1]) << 8)
                        | (u64::from(input[2]) << 16)
                        | (u64::from(input[3]) << 24)
                        | (u64::from(input[4]) << 32))
                        >> 4;
                    (
                        4usize,
                        (v & 0x3_FFFF) as usize,
                        ((v >> 18) & 0x3_FFFF) as usize,
                        5,
                    )
                }
                _ => unreachable!(),
            };
            if regen_size > MAX_ZSTD_BLOCK_BYTES {
                return Err(ArchiveError::InvalidZstd(format!(
                    "compressed literals regen size {regen_size} exceeds block max"
                )));
            }
            let end = hdr_len + comp_size;
            if end > input.len() {
                return Err(ArchiveError::InvalidZstd(
                    "compressed literals truncated".to_owned(),
                ));
            }
            let payload = &input[hdr_len..end];
            let stream_data = if lit_type == 2 {
                let (table, used) = HuffmanTable::parse(payload)?;
                *huff_slot = Some(table);
                &payload[used..]
            } else {
                payload
            };
            let table = huff_slot.as_ref().ok_or_else(|| {
                ArchiveError::InvalidZstd("treeless literals without prior Huffman table".to_owned())
            })?;
            let decoded = if streams == 1 {
                let mut out = Vec::with_capacity(regen_size);
                table.decode_stream(stream_data, regen_size, &mut out)?;
                out
            } else {
                if stream_data.len() < 6 {
                    return Err(ArchiveError::InvalidZstd(
                        "4-stream Huffman literals missing jump table".to_owned(),
                    ));
                }
                let s1 = u16::from_le_bytes([stream_data[0], stream_data[1]]) as usize;
                let s2 = u16::from_le_bytes([stream_data[2], stream_data[3]]) as usize;
                let s3 = u16::from_le_bytes([stream_data[4], stream_data[5]]) as usize;
                let data = &stream_data[6..];
                if s1 + s2 + s3 > data.len() {
                    return Err(ArchiveError::InvalidZstd(
                        "4-stream Huffman jump table out of bounds".to_owned(),
                    ));
                }
                let chunk_len = regen_size.div_ceil(4);
                let len1 = chunk_len.min(regen_size);
                let len2 = chunk_len.min(regen_size.saturating_sub(len1));
                let len3 = chunk_len.min(regen_size.saturating_sub(len1 + len2));
                let len4 = regen_size.saturating_sub(len1 + len2 + len3);
                let mut out = Vec::with_capacity(regen_size);
                table.decode_stream(&data[..s1], len1, &mut out)?;
                table.decode_stream(&data[s1..s1 + s2], len2, &mut out)?;
                table.decode_stream(&data[s1 + s2..s1 + s2 + s3], len3, &mut out)?;
                table.decode_stream(&data[s1 + s2 + s3..], len4, &mut out)?;
                out
            };
            if decoded.len() != regen_size {
                return Err(ArchiveError::InvalidZstd(format!(
                    "Huffman literals decoded {} bytes, expected {regen_size}",
                    decoded.len()
                )));
            }
            Ok((decoded, &input[end..]))
        }
        _ => unreachable!(),
    }
}

/// Forward bit reader for FSE NCount headers (LSB-first).
struct ForwardBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> ForwardBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn peek_u32(&self) -> u32 {
        let byte_idx = self.bit_pos / 8;
        let bit_off = self.bit_pos % 8;
        let mut val = 0u64;
        for i in 0..5 {
            if let Some(&b) = self.data.get(byte_idx + i) {
                val |= u64::from(b) << (i * 8);
            }
        }
        ((val >> bit_off) & 0xFFFF_FFFF) as u32
    }

    fn consume(&mut self, bits: usize) -> Result<(), ArchiveError> {
        let next = self.bit_pos.saturating_add(bits);
        if next > self.data.len().saturating_mul(8) {
            return Err(ArchiveError::InvalidZstd(
                "FSE table header truncated".to_owned(),
            ));
        }
        self.bit_pos = next;
        Ok(())
    }

    fn bytes_consumed(&self) -> usize {
        self.bit_pos.div_ceil(8)
    }
}

/// Reverse bit reader for Zstandard FSE and Huffman bitstreams (MSB-first from
/// the highest 1-bit sentinel in the final byte down to bit 0 of byte 0).
struct ReverseBitReader<'a> {
    data: &'a [u8],
    bits_left: usize,
}

impl<'a> ReverseBitReader<'a> {
    fn new(data: &'a [u8]) -> Result<Self, ArchiveError> {
        let last = *data
            .last()
            .ok_or_else(|| ArchiveError::InvalidZstd("empty reverse bitstream".to_owned()))?;
        if last == 0 {
            return Err(ArchiveError::InvalidZstd(
                "missing sentinel bit in reverse bitstream".to_owned(),
            ));
        }
        let leading_zeros = last.leading_zeros() as usize;
        // Total bits excluding the padding zeros and the sentinel 1-bit itself.
        let bits_left = data.len() * 8 - leading_zeros - 1;
        Ok(Self { data, bits_left })
    }

    fn bits_remaining(&self) -> usize {
        self.bits_left
    }

    fn read_bits(&mut self, count: u8) -> Result<u32, ArchiveError> {
        let n = count as usize;
        if n == 0 {
            return Ok(0);
        }
        if n > self.bits_left || n > 32 {
            return Err(ArchiveError::InvalidZstd(format!(
                "reverse bitstream underflow: requested {n} bits, have {}",
                self.bits_left
            )));
        }
        self.bits_left -= n;
        Ok(self.extract_bits(self.bits_left, n))
    }

    /// Peek `count` bits (zero-padded on the right if fewer than `count` bits remain).
    fn peek_bits_padded(&self, count: u8) -> u32 {
        let n = count as usize;
        if n == 0 || self.bits_left == 0 {
            return 0;
        }
        if self.bits_left >= n {
            self.extract_bits(self.bits_left - n, n)
        } else {
            let have = self.bits_left;
            self.extract_bits(0, have) << (n - have)
        }
    }

    fn extract_bits(&self, start_bit: usize, count: usize) -> u32 {
        let byte_idx = start_bit / 8;
        let bit_off = start_bit % 8;
        let mut raw = 0u64;
        for i in 0..5 {
            if let Some(&b) = self.data.get(byte_idx + i) {
                raw |= u64::from(b) << (i * 8);
            }
        }
        let mask = if count == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << count) - 1
        };
        ((raw >> bit_off) & mask) as u32
    }
}

#[derive(Clone, Copy)]
struct FseEntry {
    symbol: u8,
    num_bits: u8,
    baseline: usize,
}

#[derive(Clone)]
struct FseTable {
    accuracy_log: u8,
    entries: Vec<FseEntry>,
}

impl FseTable {
    fn rle(symbol: u8) -> Self {
        Self {
            accuracy_log: 0,
            entries: vec![FseEntry {
                symbol,
                num_bits: 0,
                baseline: 0,
            }],
        }
    }

    fn entry(&self, state: usize) -> Result<FseEntry, ArchiveError> {
        self.entries.get(state).copied().ok_or_else(|| {
            ArchiveError::InvalidZstd(format!(
                "FSE state {state} out of table bounds ({})",
                self.entries.len()
            ))
        })
    }

    fn from_distribution(
        counts: &[i16],
        accuracy_log: u8,
        max_log: u8,
    ) -> Result<Self, ArchiveError> {
        if accuracy_log > max_log {
            return Err(ArchiveError::InvalidZstd(format!(
                "FSE accuracy log {accuracy_log} exceeds max {max_log}"
            )));
        }
        let table_size = 1usize << accuracy_log;
        let table_mask = table_size - 1;
        let step = (table_size >> 1) + (table_size >> 3) + 3;

        let mut symbols = vec![0u8; table_size];
        let mut high_threshold = table_size;
        let mut next_state = vec![0usize; counts.len()];

        for (sym, &c) in counts.iter().enumerate() {
            if c == -1 {
                if high_threshold == 0 {
                    return Err(ArchiveError::InvalidZstd(
                        "FSE distribution overflow".to_owned(),
                    ));
                }
                high_threshold -= 1;
                symbols[high_threshold] = sym as u8;
                next_state[sym] = 1;
            } else if c > 0 {
                next_state[sym] = c as usize;
            }
        }

        let mut pos = 0usize;
        for (sym, &c) in counts.iter().enumerate() {
            if c <= 0 {
                continue;
            }
            for _ in 0..(c as usize) {
                symbols[pos] = sym as u8;
                pos = (pos + step) & table_mask;
                while pos >= high_threshold {
                    pos = (pos + step) & table_mask;
                }
            }
        }
        if pos != 0 {
            return Err(ArchiveError::InvalidZstd(
                "FSE symbol distribution did not sum to table size".to_owned(),
            ));
        }

        let mut entries = Vec::with_capacity(table_size);
        for &sym in &symbols {
            let ns = next_state[sym as usize];
            next_state[sym as usize] += 1;
            let high_bit = (usize::BITS - 1 - ns.leading_zeros()) as u8;
            let num_bits = accuracy_log - high_bit;
            let baseline = (ns << num_bits) - table_size;
            entries.push(FseEntry {
                symbol: sym,
                num_bits,
                baseline,
            });
        }
        Ok(Self {
            accuracy_log,
            entries,
        })
    }

    fn parse(
        data: &[u8],
        max_symbol: usize,
        max_log: u8,
    ) -> Result<(Self, usize), ArchiveError> {
        let mut reader = ForwardBitReader::new(data);
        let accuracy_log = ((reader.peek_u32() & 0xF) as u8) + 5;
        reader.consume(4)?;
        if accuracy_log > max_log {
            return Err(ArchiveError::InvalidZstd(format!(
                "FSE header accuracy log {accuracy_log} > max {max_log}"
            )));
        }

        let mut remaining = (1i32 << accuracy_log) + 1;
        let mut threshold = 1i32 << accuracy_log;
        let mut bit_count = (accuracy_log as usize) + 1;
        let mut counts = vec![0i16; max_symbol + 1];
        let mut sym = 0usize;
        let mut previous_is_zero = false;

        while remaining > 1 && sym <= max_symbol {
            if previous_is_zero {
                loop {
                    let repeat = (reader.peek_u32() & 3) as usize;
                    reader.consume(2)?;
                    sym += repeat;
                    if repeat < 3 {
                        break;
                    }
                }
                if sym > max_symbol {
                    break;
                }
            }

            let max = (2 * threshold - 1) - remaining;
            let low_mask = (threshold as u32) - 1;
            let peek = reader.peek_u32();
            let count: i32;
            if ((peek & low_mask) as i32) < max {
                count = (peek & low_mask) as i32;
                reader.consume(bit_count - 1)?;
            } else {
                let mut val = (peek & ((2 * threshold as u32) - 1)) as i32;
                if val >= threshold {
                    val -= max;
                }
                count = val;
                reader.consume(bit_count)?;
            }
            let prob = count - 1;
            remaining -= if prob < 0 { -prob } else { prob };
            counts[sym] = prob as i16;
            sym += 1;
            previous_is_zero = prob == 0;
            while remaining < threshold {
                bit_count -= 1;
                threshold >>= 1;
            }
        }
        if remaining != 1 {
            return Err(ArchiveError::InvalidZstd(format!(
                "FSE header probabilities did not normalize (remaining={remaining})"
            )));
        }

        let table = Self::from_distribution(&counts[..sym], accuracy_log, max_log)?;
        Ok((table, reader.bytes_consumed()))
    }
}

#[allow(clippy::too_many_arguments)]
fn load_sequence_table<'a>(
    mode: u8,
    data: &[u8],
    pos: &mut usize,
    slot: &'a mut Option<FseTable>,
    default_dist: &[i16],
    default_log: u8,
    max_symbol: usize,
    max_log: u8,
) -> Result<&'a FseTable, ArchiveError> {
    match mode {
        0 => {
            *slot = Some(FseTable::from_distribution(
                default_dist,
                default_log,
                max_log,
            )?);
            Ok(slot.as_ref().unwrap())
        }
        1 => {
            let sym = *data.get(*pos).ok_or_else(|| {
                ArchiveError::InvalidZstd("truncated RLE sequence symbol".to_owned())
            })?;
            *pos += 1;
            if (sym as usize) > max_symbol {
                return Err(ArchiveError::InvalidZstd(format!(
                    "RLE sequence symbol {sym} > max {max_symbol}"
                )));
            }
            *slot = Some(FseTable::rle(sym));
            Ok(slot.as_ref().unwrap())
        }
        2 => {
            let (table, used) = FseTable::parse(&data[*pos..], max_symbol, max_log)?;
            *pos += used;
            *slot = Some(table);
            Ok(slot.as_ref().unwrap())
        }
        3 => slot.as_ref().ok_or_else(|| {
            ArchiveError::InvalidZstd("repeat FSE mode without prior table".to_owned())
        }),
        _ => unreachable!(),
    }
}

#[derive(Clone, Copy)]
struct HuffEntry {
    symbol: u8,
    num_bits: u8,
}

#[derive(Clone)]
struct HuffmanTable {
    max_bits: u8,
    entries: Vec<HuffEntry>,
}

impl HuffmanTable {
    fn parse(data: &[u8]) -> Result<(Self, usize), ArchiveError> {
        let header_byte = *data
            .first()
            .ok_or_else(|| ArchiveError::InvalidZstd("empty Huffman header".to_owned()))?;
        let (mut weights, consumed) = if header_byte >= 128 {
            let num_weights = (header_byte - 127) as usize;
            let byte_len = num_weights.div_ceil(2);
            if 1 + byte_len > data.len() {
                return Err(ArchiveError::InvalidZstd(
                    "direct Huffman weights truncated".to_owned(),
                ));
            }
            let mut weights = Vec::with_capacity(num_weights + 1);
            for i in 0..num_weights {
                let b = data[1 + i / 2];
                let w = if i % 2 == 0 { b >> 4 } else { b & 0xF };
                weights.push(w);
            }
            (weights, 1 + byte_len)
        } else {
            let comp_len = header_byte as usize;
            if 1 + comp_len > data.len() {
                return Err(ArchiveError::InvalidZstd(
                    "FSE Huffman weights truncated".to_owned(),
                ));
            }
            let payload = &data[1..1 + comp_len];
            let (fse, hdr_used) = FseTable::parse(payload, 12, 6)?;
            if hdr_used >= payload.len() {
                return Err(ArchiveError::InvalidZstd(
                    "FSE Huffman weights missing bitstream".to_owned(),
                ));
            }
            let mut bits = ReverseBitReader::new(&payload[hdr_used..])?;
            let mut state1 = bits.read_bits(fse.accuracy_log)? as usize;
            let mut state2 = bits.read_bits(fse.accuracy_log)? as usize;
            let mut weights = Vec::with_capacity(256);
            loop {
                if weights.len() >= 255 {
                    return Err(ArchiveError::InvalidZstd(
                        "too many Huffman weights (> 255)".to_owned(),
                    ));
                }
                let e1 = fse.entry(state1)?;
                weights.push(e1.symbol);
                if (e1.num_bits as usize) > bits.bits_remaining() {
                    let e2 = fse.entry(state2)?;
                    weights.push(e2.symbol);
                    break;
                }
                let add1 = bits.read_bits(e1.num_bits)? as usize;
                state1 = e1.baseline + add1;

                if weights.len() >= 255 {
                    return Err(ArchiveError::InvalidZstd(
                        "too many Huffman weights (> 255)".to_owned(),
                    ));
                }
                let e2 = fse.entry(state2)?;
                weights.push(e2.symbol);
                if (e2.num_bits as usize) > bits.bits_remaining() {
                    let e1_final = fse.entry(state1)?;
                    weights.push(e1_final.symbol);
                    break;
                }
                let add2 = bits.read_bits(e2.num_bits)? as usize;
                state2 = e2.baseline + add2;
            }
            (weights, 1 + comp_len)
        };

        if weights.is_empty() || weights.len() > 255 {
            return Err(ArchiveError::InvalidZstd(
                "invalid Huffman weight count".to_owned(),
            ));
        }

        let mut weight_sum = 0u32;
        for &w in &weights {
            if w > 11 {
                return Err(ArchiveError::InvalidZstd(format!(
                    "Huffman weight {w} exceeds 11"
                )));
            }
            if w > 0 {
                weight_sum = weight_sum.saturating_add(1u32 << (w - 1));
            }
        }
        if weight_sum == 0 {
            return Err(ArchiveError::InvalidZstd(
                "all Huffman weights are zero".to_owned(),
            ));
        }
        let max_bits = ((32 - weight_sum.leading_zeros()) as u8).max(1);
        if max_bits > 11 {
            return Err(ArchiveError::InvalidZstd(format!(
                "Huffman max_bits {max_bits} exceeds 11"
            )));
        }
        let total = 1u32 << max_bits;
        let left = total
            .checked_sub(weight_sum)
            .ok_or_else(|| ArchiveError::InvalidZstd("Huffman weight sum overflow".to_owned()))?;
        if left == 0 || !left.is_power_of_two() {
            return Err(ArchiveError::InvalidZstd(format!(
                "invalid final Huffman weight remainder {left}"
            )));
        }
        let last_weight = (left.trailing_zeros() as u8) + 1;
        weights.push(last_weight);

        let mut rank_count = [0usize; 12];
        for &w in &weights {
            if w > 0 {
                rank_count[w as usize] += 1;
            }
        }
        let mut rank_idx = [0usize; 12];
        let mut next = 0usize;
        for w in 1..=(max_bits as usize) {
            rank_idx[w] = next;
            next += rank_count[w] * (1usize << (w - 1));
        }
        if next != (1usize << max_bits) {
            return Err(ArchiveError::InvalidZstd(
                "Huffman table did not fill power-of-two slots".to_owned(),
            ));
        }

        let mut entries = vec![
            HuffEntry {
                symbol: 0,
                num_bits: 0,
            };
            1usize << max_bits
        ];
        for (sym, &w) in weights.iter().enumerate() {
            if w == 0 {
                continue;
            }
            let num_bits = max_bits + 1 - w;
            let span = 1usize << (w - 1);
            let start = rank_idx[w as usize];
            rank_idx[w as usize] += span;
            for slot in &mut entries[start..start + span] {
                *slot = HuffEntry {
                    symbol: sym as u8,
                    num_bits,
                };
            }
        }

        Ok((Self { max_bits, entries }, consumed))
    }

    fn decode_stream(
        &self,
        data: &[u8],
        expected_len: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), ArchiveError> {
        let mut bits = ReverseBitReader::new(data)?;
        for _ in 0..expected_len {
            let peek = bits.peek_bits_padded(self.max_bits) as usize;
            let entry = self.entries[peek];
            if entry.num_bits == 0 || (entry.num_bits as usize) > bits.bits_remaining() {
                return Err(ArchiveError::InvalidZstd(
                    "Huffman literal bitstream underflow".to_owned(),
                ));
            }
            let _ = bits.read_bits(entry.num_bits)?;
            out.push(entry.symbol);
        }
        if bits.bits_remaining() != 0 {
            return Err(ArchiveError::InvalidZstd(format!(
                "Huffman literal stream has {} trailing bits",
                bits.bits_remaining()
            )));
        }
        Ok(())
    }
}

// -- RFC 8878 Predefined Tables ----------------------------------------------

const LL_DEFAULT_LOG: u8 = 6;
const LL_DEFAULT_DIST: [i16; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1,
    1, -1, -1, -1, -1,
];

const ML_DEFAULT_LOG: u8 = 6;
const ML_DEFAULT_DIST: [i16; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];

const OF_DEFAULT_LOG: u8 = 5;
const OF_DEFAULT_DIST: [i16; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

const LL_TABLE: [(usize, u8); 36] = [
    (0, 0), (1, 0), (2, 0), (3, 0), (4, 0), (5, 0), (6, 0), (7, 0),
    (8, 0), (9, 0), (10, 0), (11, 0), (12, 0), (13, 0), (14, 0), (15, 0),
    (16, 1), (18, 1), (20, 1), (22, 1), (24, 2), (28, 2), (32, 3), (40, 3),
    (48, 4), (64, 6), (128, 7), (256, 8), (512, 9), (1024, 10), (2048, 11), (4096, 12),
    (8192, 13), (16384, 14), (32768, 15), (65536, 16),
];

const ML_TABLE: [(usize, u8); 53] = [
    (3, 0), (4, 0), (5, 0), (6, 0), (7, 0), (8, 0), (9, 0), (10, 0),
    (11, 0), (12, 0), (13, 0), (14, 0), (15, 0), (16, 0), (17, 0), (18, 0),
    (19, 0), (20, 0), (21, 0), (22, 0), (23, 0), (24, 0), (25, 0), (26, 0),
    (27, 0), (28, 0), (29, 0), (30, 0), (31, 0), (32, 0), (33, 0), (34, 0),
    (35, 1), (37, 1), (39, 1), (41, 1), (43, 2), (47, 2), (51, 3), (59, 3),
    (67, 4), (83, 4), (99, 5), (131, 7), (259, 8), (515, 9), (1027, 10), (2051, 11),
    (4099, 12), (8195, 13), (16387, 14), (32771, 15), (65539, 16),
];

// -- Streaming XXH64 (RFC 8878 Content Checksum, seed 0) ---------------------

const XXH_P1: u64 = 0x9E37_79B1_85EB_CA87;
const XXH_P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const XXH_P3: u64 = 0x1656_67B1_9E37_79F9;
const XXH_P4: u64 = 0x85EB_CA77_C2B2_AE63;
const XXH_P5: u64 = 0x27D4_EB2F_1656_67C5;

struct Xxh64 {
    total_len: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    v4: u64,
    mem: [u8; 32],
    mem_len: usize,
}

impl Xxh64 {
    fn new() -> Self {
        Self {
            total_len: 0,
            v1: XXH_P1.wrapping_add(XXH_P2),
            v2: XXH_P2,
            v3: 0,
            v4: 0u64.wrapping_sub(XXH_P1),
            mem: [0; 32],
            mem_len: 0,
        }
    }

    fn round(acc: u64, lane: u64) -> u64 {
        acc.wrapping_add(lane.wrapping_mul(XXH_P2))
            .rotate_left(31)
            .wrapping_mul(XXH_P1)
    }

    fn merge_round(acc: u64, val: u64) -> u64 {
        let v = Self::round(0, val);
        (acc ^ v).wrapping_mul(XXH_P1).wrapping_add(XXH_P4)
    }

    fn process_stripe(&mut self, stripe: &[u8]) {
        let l1 = u64::from_le_bytes(stripe[0..8].try_into().unwrap());
        let l2 = u64::from_le_bytes(stripe[8..16].try_into().unwrap());
        let l3 = u64::from_le_bytes(stripe[16..24].try_into().unwrap());
        let l4 = u64::from_le_bytes(stripe[24..32].try_into().unwrap());
        self.v1 = Self::round(self.v1, l1);
        self.v2 = Self::round(self.v2, l2);
        self.v3 = Self::round(self.v3, l3);
        self.v4 = Self::round(self.v4, l4);
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u64);
        if self.mem_len > 0 {
            let need = 32 - self.mem_len;
            if input.len() < need {
                self.mem[self.mem_len..self.mem_len + input.len()].copy_from_slice(input);
                self.mem_len += input.len();
                return;
            }
            self.mem[self.mem_len..32].copy_from_slice(&input[..need]);
            let stripe = self.mem;
            self.process_stripe(&stripe);
            self.mem_len = 0;
            input = &input[need..];
        }
        while input.len() >= 32 {
            self.process_stripe(&input[..32]);
            input = &input[32..];
        }
        if !input.is_empty() {
            self.mem[..input.len()].copy_from_slice(input);
            self.mem_len = input.len();
        }
    }

    fn finish(&self) -> u64 {
        let mut h = if self.total_len >= 32 {
            let mut acc = self
                .v1
                .rotate_left(1)
                .wrapping_add(self.v2.rotate_left(7))
                .wrapping_add(self.v3.rotate_left(12))
                .wrapping_add(self.v4.rotate_left(18));
            acc = Self::merge_round(acc, self.v1);
            acc = Self::merge_round(acc, self.v2);
            acc = Self::merge_round(acc, self.v3);
            Self::merge_round(acc, self.v4)
        } else {
            XXH_P5
        };
        h = h.wrapping_add(self.total_len);

        let mut pos = 0usize;
        while pos + 8 <= self.mem_len {
            let lane = u64::from_le_bytes(self.mem[pos..pos + 8].try_into().unwrap());
            h ^= Self::round(0, lane);
            h = h.rotate_left(27).wrapping_mul(XXH_P1).wrapping_add(XXH_P4);
            pos += 8;
        }
        if pos + 4 <= self.mem_len {
            let lane = u64::from(u32::from_le_bytes(
                self.mem[pos..pos + 4].try_into().unwrap(),
            ));
            h ^= lane.wrapping_mul(XXH_P1);
            h = h.rotate_left(23).wrapping_mul(XXH_P2).wrapping_add(XXH_P3);
            pos += 4;
        }
        while pos < self.mem_len {
            h ^= u64::from(self.mem[pos]).wrapping_mul(XXH_P5);
            h = h.rotate_left(11).wrapping_mul(XXH_P1);
            pos += 1;
        }
        h ^= h >> 33;
        h = h.wrapping_mul(XXH_P2);
        h ^= h >> 29;
        h = h.wrapping_mul(XXH_P3);
        h ^= h >> 32;
        h
    }
}

// -- Streaming Safe POSIX ustar / PAX Tar Extractor --------------------------

enum TarParseState {
    Header,
    FileBody {
        file: File,
        remaining: u64,
        pad: usize,
    },
    MetaBody {
        kind: MetaKind,
        buf: Vec<u8>,
        remaining: usize,
        pad: usize,
    },
    Padding {
        remaining: usize,
    },
    Eof,
}

#[derive(Clone, Copy)]
enum MetaKind {
    GnuLongName,
    PaxLocal,
    PaxGlobal,
}

struct SafeTarSink<'a> {
    dest_dir: &'a Path,
    required_prefix: Option<&'a str>,
    max_file_bytes: u64,
    max_file_count: u64,
    cancel: &'a AtomicBool,
    header_buf: [u8; 512],
    header_fill: usize,
    zero_blocks: usize,
    state: TarParseState,
    pending_gnu_longname: Option<String>,
    pending_pax_local: HashMap<String, String>,
    pax_global: HashMap<String, String>,
    seen_files: HashSet<String>,
    seen_dirs: HashSet<String>,
    files_extracted: u64,
    dirs_created: u64,
    file_bytes_extracted: u64,
}

impl<'a> SafeTarSink<'a> {
    fn new(
        dest_dir: &'a Path,
        required_prefix: Option<&'a str>,
        max_file_bytes: u64,
        max_file_count: u64,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            dest_dir,
            required_prefix,
            max_file_bytes,
            max_file_count,
            cancel,
            header_buf: [0; 512],
            header_fill: 0,
            zero_blocks: 0,
            state: TarParseState::Header,
            pending_gnu_longname: None,
            pending_pax_local: HashMap::new(),
            pax_global: HashMap::new(),
            seen_files: HashSet::new(),
            seen_dirs: HashSet::new(),
            files_extracted: 0,
            dirs_created: 0,
            file_bytes_extracted: 0,
        }
    }

    fn push(&mut self, mut chunk: &[u8]) -> Result<(), ArchiveError> {
        while !chunk.is_empty() {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(ArchiveError::Cancelled);
            }
            match &mut self.state {
                TarParseState::Header => {
                    let take = (512 - self.header_fill).min(chunk.len());
                    self.header_buf[self.header_fill..self.header_fill + take]
                        .copy_from_slice(&chunk[..take]);
                    self.header_fill += take;
                    chunk = &chunk[take..];
                    if self.header_fill == 512 {
                        self.header_fill = 0;
                        let block = self.header_buf;
                        self.handle_header(&block)?;
                    }
                }
                TarParseState::FileBody {
                    file,
                    remaining,
                    pad,
                } => {
                    let take = (*remaining).min(chunk.len() as u64) as usize;
                    file.write_all(&chunk[..take])?;
                    *remaining -= take as u64;
                    chunk = &chunk[take..];
                    if *remaining == 0 {
                        let next_pad = *pad;
                        self.state = if next_pad > 0 {
                            TarParseState::Padding {
                                remaining: next_pad,
                            }
                        } else {
                            TarParseState::Header
                        };
                    }
                }
                TarParseState::MetaBody {
                    kind,
                    buf,
                    remaining,
                    pad,
                } => {
                    let take = (*remaining).min(chunk.len());
                    buf.extend_from_slice(&chunk[..take]);
                    *remaining -= take;
                    chunk = &chunk[take..];
                    if *remaining == 0 {
                        let kind = *kind;
                        let next_pad = *pad;
                        let payload = std::mem::take(buf);
                        self.apply_meta(kind, &payload)?;
                        self.state = if next_pad > 0 {
                            TarParseState::Padding {
                                remaining: next_pad,
                            }
                        } else {
                            TarParseState::Header
                        };
                    }
                }
                TarParseState::Padding { remaining } => {
                    let take = (*remaining).min(chunk.len());
                    *remaining -= take;
                    chunk = &chunk[take..];
                    if *remaining == 0 {
                        self.state = TarParseState::Header;
                    }
                }
                TarParseState::Eof => {
                    if chunk.iter().any(|&b| b != 0) {
                        return Err(ArchiveError::InvalidTar(
                            "unexpected non-zero trailing data after tar EOF".to_owned(),
                        ));
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    fn finish(self, tar_bytes_decoded: u64) -> Result<ExtractStats, ArchiveError> {
        if self.header_fill != 0 {
            return Err(ArchiveError::InvalidTar(
                "truncated 512-byte tar block".to_owned(),
            ));
        }
        match self.state {
            TarParseState::Header | TarParseState::Eof => {}
            _ => {
                return Err(ArchiveError::InvalidTar(
                    "archive ended mid-entry".to_owned(),
                ));
            }
        }
        if self.pending_gnu_longname.is_some() || !self.pending_pax_local.is_empty() {
            return Err(ArchiveError::InvalidTar(
                "dangling tar metadata header at EOF".to_owned(),
            ));
        }
        Ok(ExtractStats {
            files_extracted: self.files_extracted,
            dirs_created: self.dirs_created,
            file_bytes_extracted: self.file_bytes_extracted,
            tar_bytes_decoded,
        })
    }

    fn handle_header(&mut self, block: &[u8; 512]) -> Result<(), ArchiveError> {
        if block.iter().all(|&b| b == 0) {
            self.zero_blocks += 1;
            if self.zero_blocks >= 2 {
                self.state = TarParseState::Eof;
            }
            return Ok(());
        }
        if self.zero_blocks > 0 {
            return Err(ArchiveError::InvalidTar(
                "non-zero tar block after EOF marker".to_owned(),
            ));
        }

        verify_tar_checksum(block)?;
        let typeflag = block[156];
        let header_size = parse_tar_size(&block[124..136])?;
        let mode = parse_tar_octal(&block[100..108])?;

        match typeflag {
            b'L' => {
                self.begin_meta(MetaKind::GnuLongName, header_size)?;
                return Ok(());
            }
            b'x' => {
                self.begin_meta(MetaKind::PaxLocal, header_size)?;
                return Ok(());
            }
            b'g' => {
                self.begin_meta(MetaKind::PaxGlobal, header_size)?;
                return Ok(());
            }
            _ => {}
        }

        let local_pax = std::mem::take(&mut self.pending_pax_local);
        let gnu_long = self.pending_gnu_longname.take();
        if local_pax.contains_key("linkpath") || self.pax_global.contains_key("linkpath") {
            return Err(ArchiveError::DisallowedEntryType {
                kind: "pax-link".to_owned(),
                path: String::new(),
            });
        }

        let raw_path = if let Some(p) = local_pax.get("path") {
            p.clone()
        } else if let Some(p) = gnu_long {
            p
        } else {
            let name = cstr_utf8(&block[0..100])?;
            let prefix = if &block[257..262] == b"ustar" {
                cstr_utf8(&block[345..500])?
            } else {
                ""
            };
            if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            }
        };

        let size = if let Some(s) = local_pax.get("size") {
            s.parse::<u64>()
                .map_err(|_| ArchiveError::InvalidTar(format!("invalid PAX size {s:?}")))?
        } else {
            header_size
        };

        let pad = ((512 - (size % 512)) % 512) as usize;

        match typeflag {
            b'0' | b'\0' => {
                let (norm_key, rel_path) = validate_tar_entry_path(&raw_path, false)?;
                if let Some(prefix) = self.required_prefix {
                    let allowed = norm_key
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('/'));
                    if !allowed {
                        return Err(ArchiveError::UnsafePath {
                            path: raw_path,
                            reason: format!(
                                "file entry lies outside required extract_subdir `{prefix}/`"
                            ),
                        });
                    }
                }
                if self.seen_files.contains(&norm_key) || self.seen_dirs.contains(&norm_key) {
                    return Err(ArchiveError::DuplicatePath { path: raw_path });
                }
                if self.files_extracted >= self.max_file_count {
                    return Err(ArchiveError::FileCountOverflow {
                        limit: self.max_file_count,
                    });
                }
                let next_bytes = self.file_bytes_extracted.saturating_add(size);
                if next_bytes > self.max_file_bytes {
                    return Err(ArchiveError::UncompressedSizeOverflow {
                        limit: self.max_file_bytes,
                    });
                }
                let target_path = self.dest_dir.join(&rel_path);
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let file = create_extracted_file(&target_path, mode)?;
                self.seen_files.insert(norm_key);
                self.files_extracted += 1;
                self.file_bytes_extracted = next_bytes;
                if size > 0 {
                    self.state = TarParseState::FileBody {
                        file,
                        remaining: size,
                        pad,
                    };
                } else {
                    self.state = TarParseState::Header;
                }
                Ok(())
            }
            b'5' => {
                if size != 0 {
                    return Err(ArchiveError::InvalidTar(format!(
                        "directory entry {raw_path:?} has non-zero size {size}"
                    )));
                }
                let trimmed = raw_path.trim_end_matches('/');
                if trimmed == "." || trimmed.is_empty() {
                    // Top-level `./` directory marker is benign.
                    return Ok(());
                }
                let (norm_key, rel_path) = validate_tar_entry_path(&raw_path, true)?;
                if let Some(prefix) = self.required_prefix {
                    let is_exact = norm_key == prefix;
                    let is_under = norm_key
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('/'));
                    let is_ancestor = prefix
                        .strip_prefix(&norm_key)
                        .is_some_and(|rest| rest.starts_with('/'));
                    if !(is_exact || is_under || is_ancestor) {
                        return Err(ArchiveError::UnsafePath {
                            path: raw_path,
                            reason: format!(
                                "directory entry lies outside required extract_subdir `{prefix}/`"
                            ),
                        });
                    }
                }
                if self.seen_files.contains(&norm_key) {
                    return Err(ArchiveError::DuplicatePath { path: raw_path });
                }
                if self.seen_dirs.insert(norm_key) {
                    fs::create_dir_all(self.dest_dir.join(&rel_path))?;
                    self.dirs_created += 1;
                }
                Ok(())
            }
            b'1' => Err(ArchiveError::DisallowedEntryType {
                kind: "hardlink".to_owned(),
                path: raw_path,
            }),
            b'2' => Err(ArchiveError::DisallowedEntryType {
                kind: "symlink".to_owned(),
                path: raw_path,
            }),
            b'3' => Err(ArchiveError::DisallowedEntryType {
                kind: "char-device".to_owned(),
                path: raw_path,
            }),
            b'4' => Err(ArchiveError::DisallowedEntryType {
                kind: "block-device".to_owned(),
                path: raw_path,
            }),
            b'6' => Err(ArchiveError::DisallowedEntryType {
                kind: "fifo".to_owned(),
                path: raw_path,
            }),
            other => Err(ArchiveError::DisallowedEntryType {
                kind: format!("type-0x{other:02x}"),
                path: raw_path,
            }),
        }
    }

    fn begin_meta(&mut self, kind: MetaKind, size: u64) -> Result<(), ArchiveError> {
        if size > MAX_TAR_META_BYTES as u64 {
            return Err(ArchiveError::InvalidTar(format!(
                "tar metadata payload {size} exceeds limit {MAX_TAR_META_BYTES}"
            )));
        }
        let len = size as usize;
        let pad = (512 - (len % 512)) % 512;
        if len == 0 {
            self.apply_meta(kind, &[])?;
            self.state = TarParseState::Header;
        } else {
            self.state = TarParseState::MetaBody {
                kind,
                buf: Vec::with_capacity(len),
                remaining: len,
                pad,
            };
        }
        Ok(())
    }

    fn apply_meta(&mut self, kind: MetaKind, payload: &[u8]) -> Result<(), ArchiveError> {
        match kind {
            MetaKind::GnuLongName => {
                let end = payload.iter().position(|&b| b == 0).unwrap_or(payload.len());
                let text = std::str::from_utf8(&payload[..end]).map_err(|_| {
                    ArchiveError::InvalidTar("GNU longname is not valid UTF-8".to_owned())
                })?;
                self.pending_gnu_longname = Some(text.to_owned());
            }
            MetaKind::PaxLocal => parse_pax_records(payload, &mut self.pending_pax_local)?,
            MetaKind::PaxGlobal => parse_pax_records(payload, &mut self.pax_global)?,
        }
        Ok(())
    }
}

fn create_extracted_file(path: &Path, mode: u64) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Strip setuid/setgid/sticky and world-writable bits; preserve user exec bit.
        let safe_mode = if (mode & 0o111) != 0 { 0o755 } else { 0o644 };
        opts.mode(safe_mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(path)
}

fn verify_tar_checksum(block: &[u8; 512]) -> Result<(), ArchiveError> {
    let expected = parse_tar_octal(&block[148..156])?;
    let mut unsigned_sum = 0u64;
    let mut signed_sum = 0i64;
    for (idx, &b) in block.iter().enumerate() {
        let byte = if (148..156).contains(&idx) { b' ' } else { b };
        unsigned_sum += u64::from(byte);
        signed_sum += i64::from(byte as i8);
    }
    if unsigned_sum == expected || (signed_sum >= 0 && signed_sum as u64 == expected) {
        Ok(())
    } else {
        Err(ArchiveError::InvalidTar(format!(
            "tar header checksum mismatch (expected {expected}, unsigned {unsigned_sum})"
        )))
    }
}

fn parse_tar_octal(field: &[u8]) -> Result<u64, ArchiveError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end])
        .map_err(|_| ArchiveError::InvalidTar("non-UTF8 octal header field".to_owned()))?
        .trim_matches(|c: char| c == ' ' || c == '\0');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8)
        .map_err(|_| ArchiveError::InvalidTar(format!("invalid octal field {text:?}")))
}

fn parse_tar_size(field: &[u8]) -> Result<u64, ArchiveError> {
    // Support POSIX/GNU base-256 big-endian sizes (high bit set on first byte).
    if let Some(&first) = field.first() {
        if (first & 0x80) != 0 {
            if first != 0x80 {
                return Err(ArchiveError::InvalidTar(
                    "negative or oversized base-256 tar size".to_owned(),
                ));
            }
            let mut val = 0u64;
            for &b in &field[1..] {
                val = val
                    .checked_shl(8)
                    .ok_or_else(|| ArchiveError::InvalidTar("tar size overflow".to_owned()))?
                    | u64::from(b);
            }
            return Ok(val);
        }
    }
    parse_tar_octal(field)
}

fn cstr_utf8(field: &[u8]) -> Result<&str, ArchiveError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end])
        .map_err(|_| ArchiveError::InvalidTar("non-UTF8 path in tar header".to_owned()))
}

fn parse_pax_records(
    payload: &[u8],
    out: &mut HashMap<String, String>,
) -> Result<(), ArchiveError> {
    let mut pos = 0usize;
    while pos < payload.len() {
        let rest = &payload[pos..];
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| ArchiveError::InvalidTar("malformed PAX record".to_owned()))?;
        let len_str = std::str::from_utf8(&rest[..space])
            .map_err(|_| ArchiveError::InvalidTar("non-UTF8 PAX length".to_owned()))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| ArchiveError::InvalidTar(format!("invalid PAX length {len_str:?}")))?;
        if rec_len <= space + 1 || pos + rec_len > payload.len() {
            return Err(ArchiveError::InvalidTar(
                "PAX record length out of bounds".to_owned(),
            ));
        }
        let body = &rest[space + 1..rec_len];
        let body = body.strip_suffix(b"\n").unwrap_or(body);
        if let Some(eq) = body.iter().position(|&b| b == b'=') {
            let key = std::str::from_utf8(&body[..eq])
                .map_err(|_| ArchiveError::InvalidTar("non-UTF8 PAX key".to_owned()))?;
            let val = std::str::from_utf8(&body[eq + 1..])
                .map_err(|_| ArchiveError::InvalidTar("non-UTF8 PAX value".to_owned()))?;
            out.insert(key.to_owned(), val.to_owned());
        }
        pos += rec_len;
    }
    Ok(())
}

/// Strictly validate a tar entry path and return `(normalized_key, relative_path)`.
///
/// Rejects: empty paths, NULs, control characters, leading `/`, any `\`,
/// `..`, Windows drive prefixes (`C:`), and any `:` in any segment.
pub fn validate_tar_entry_path(raw: &str, is_dir: bool) -> Result<(String, PathBuf), ArchiveError> {
    if raw.is_empty() {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_owned(),
            reason: "empty path".to_owned(),
        });
    }
    if raw.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_owned(),
            reason: "contains NUL or control character".to_owned(),
        });
    }
    if raw.starts_with('/') {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_owned(),
            reason: "leading slash (absolute path)".to_owned(),
        });
    }
    if raw.contains('\\') {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_owned(),
            reason: "contains backslash".to_owned(),
        });
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_owned(),
            reason: "contains Windows drive letter".to_owned(),
        });
    }
    if raw.contains(':') {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_owned(),
            reason: "contains colon".to_owned(),
        });
    }

    let trimmed = if is_dir {
        raw.trim_end_matches('/')
    } else {
        if raw.ends_with('/') {
            return Err(ArchiveError::UnsafePath {
                path: raw.to_owned(),
                reason: "regular file path ends with slash".to_owned(),
            });
        }
        raw
    };

    let mut segments = Vec::new();
    let mut rel = PathBuf::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() {
            return Err(ArchiveError::UnsafePath {
                path: raw.to_owned(),
                reason: "contains empty path segment".to_owned(),
            });
        }
        if seg == "." {
            if segments.is_empty() {
                // Allow benign leading `./` prefix emitted by `tar -cf ... .`.
                continue;
            }
            return Err(ArchiveError::UnsafePath {
                path: raw.to_owned(),
                reason: "contains interior dot segment".to_owned(),
            });
        }
        if seg == ".." {
            return Err(ArchiveError::UnsafePath {
                path: raw.to_owned(),
                reason: "contains parent directory traversal (`..`)".to_owned(),
            });
        }
        segments.push(seg);
        rel.push(seg);
    }

    if segments.is_empty() {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_owned(),
            reason: "resolves to empty relative path".to_owned(),
        });
    }

    Ok((segments.join("/"), rel))
}

/// Deterministic test-only builders for valid POSIX ustar tar streams and
/// RFC 8878 Zstandard frames (so tests run identically on every OS without
/// requiring external CLI binaries).
#[cfg(test)]
pub(crate) mod test_helpers {
    use super::*;

    pub struct TarBuilder {
        buf: Vec<u8>,
    }

    impl TarBuilder {
        pub fn new() -> Self {
            Self { buf: Vec::new() }
        }

        pub fn add_file(&mut self, path: &str, mode: u32, data: &[u8]) {
            self.push_entry(path, b'0', mode, data, "");
        }

        /// Add a regular file using a POSIX.1-2001 PAX `x` extended header
        /// (`path=...`), matching Python `tarfile.PAX_FORMAT` for >100-char paths.
        pub fn add_pax_file(&mut self, path: &str, mode: u32, data: &[u8]) {
            let record_body = format!("path={path}\n");
            let mut total_len = record_body.len() + 2;
            loop {
                let candidate = format!("{total_len} {record_body}");
                if candidate.len() == total_len {
                    let pax_bytes = candidate.as_bytes();
                    self.push_single_header("PaxHeaders.0/entry", b'x', 0o644, pax_bytes.len() as u64, "");
                    self.buf.extend_from_slice(pax_bytes);
                    let pad = (512 - (pax_bytes.len() % 512)) % 512;
                    self.buf.resize(self.buf.len() + pad, 0);
                    break;
                }
                total_len = candidate.len();
            }
            let short_name = &path[..path.len().min(100)];
            self.push_single_header(short_name, b'0', mode, data.len() as u64, "");
            self.buf.extend_from_slice(data);
            let pad = (512 - (data.len() % 512)) % 512;
            self.buf.resize(self.buf.len() + pad, 0);
        }

        pub fn add_dir(&mut self, path: &str, mode: u32) {
            self.push_entry(path, b'5', mode, &[], "");
        }

        pub fn add_symlink(&mut self, path: &str, target: &str) {
            self.push_entry(path, b'2', 0o777, &[], target);
        }

        pub fn add_hardlink(&mut self, path: &str, target: &str) {
            self.push_entry(path, b'1', 0o644, &[], target);
        }

        pub fn add_fifo(&mut self, path: &str) {
            self.push_entry(path, b'6', 0o644, &[], "");
        }

        fn push_entry(&mut self, path: &str, typeflag: u8, mode: u32, data: &[u8], linkname: &str) {
            if path.len() > 100 {
                let mut long_bytes = path.as_bytes().to_vec();
                long_bytes.push(0);
                self.push_single_header("././@LongLink", b'L', 0o644, long_bytes.len() as u64, "");
                self.buf.extend_from_slice(&long_bytes);
                let pad = (512 - (long_bytes.len() % 512)) % 512;
                self.buf.resize(self.buf.len() + pad, 0);
            }
            let short_name = &path[..path.len().min(100)];
            self.push_single_header(short_name, typeflag, mode, data.len() as u64, linkname);
            self.buf.extend_from_slice(data);
            let pad = (512 - (data.len() % 512)) % 512;
            self.buf.resize(self.buf.len() + pad, 0);
        }

        fn push_single_header(
            &mut self,
            name: &str,
            typeflag: u8,
            mode: u32,
            size: u64,
            linkname: &str,
        ) {
            let mut hdr = [0u8; 512];
            let name_bytes = name.as_bytes();
            hdr[..name_bytes.len().min(100)]
                .copy_from_slice(&name_bytes[..name_bytes.len().min(100)]);
            write_octal(&mut hdr[100..108], u64::from(mode));
            write_octal(&mut hdr[108..116], 0);
            write_octal(&mut hdr[116..124], 0);
            write_octal(&mut hdr[124..136], size);
            write_octal(&mut hdr[136..148], 0);
            hdr[148..156].fill(b' ');
            hdr[156] = typeflag;
            let link_bytes = linkname.as_bytes();
            hdr[157..157 + link_bytes.len().min(100)]
                .copy_from_slice(&link_bytes[..link_bytes.len().min(100)]);
            hdr[257..263].copy_from_slice(b"ustar\0");
            hdr[263..265].copy_from_slice(b"00");
            let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
            let cksum = format!("{sum:06o}\0 ");
            hdr[148..156].copy_from_slice(cksum.as_bytes());
            self.buf.extend_from_slice(&hdr);
        }

        pub fn finish(mut self) -> Vec<u8> {
            self.buf.resize(self.buf.len() + 1024, 0);
            self.buf
        }
    }

    fn write_octal(dst: &mut [u8], value: u64) {
        let width = dst.len() - 1;
        let text = format!("{value:0width$o}");
        let bytes = text.as_bytes();
        let start = bytes.len().saturating_sub(width);
        dst[..width].copy_from_slice(&bytes[start..]);
        dst[width] = 0;
    }

    /// Encode `payload` as a valid RFC 8878 Zstandard frame with raw blocks
    /// and a real XXH64 content checksum.
    pub fn encode_zstd_raw_frame(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 32);
        out.extend_from_slice(&ZSTD_MAGIC.to_le_bytes());
        // FHD: fcs_flag=2 (4-byte FCS), single_segment=1, content_checksum=1
        let fhd = (2u8 << 6) | (1u8 << 5) | (1u8 << 2);
        out.push(fhd);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());

        if payload.is_empty() {
            // Single empty raw last block
            let hdr = 1u32; // last_block=1, type=0 (Raw), size=0
            out.extend_from_slice(&hdr.to_le_bytes()[..3]);
        } else {
            let chunks: Vec<&[u8]> = payload.chunks(MAX_ZSTD_BLOCK_BYTES).collect();
            for (idx, chunk) in chunks.iter().enumerate() {
                let last = u32::from(idx + 1 == chunks.len());
                let hdr = last | ((chunk.len() as u32) << 3);
                out.extend_from_slice(&hdr.to_le_bytes()[..3]);
                out.extend_from_slice(chunk);
            }
        }

        let mut hasher = Xxh64::new();
        hasher.update(payload);
        let checksum = (hasher.finish() & 0xFFFF_FFFF) as u32;
        out.extend_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Encode `payload` as a valid RFC 8878 Zstandard frame containing a
    /// single RLE block (useful for testing decompression bomb limits).
    pub fn encode_zstd_rle_frame(byte: u8, count: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ZSTD_MAGIC.to_le_bytes());
        let fhd = (2u8 << 6) | (1u8 << 5); // 4-byte FCS, single segment, no checksum
        out.push(fhd);
        out.extend_from_slice(&(count as u32).to_le_bytes());
        let mut remaining = count;
        while remaining > 0 {
            let step = remaining.min(MAX_ZSTD_BLOCK_BYTES);
            remaining -= step;
            let last = u32::from(remaining == 0);
            let hdr = last | (1u32 << 1) | ((step as u32) << 3);
            out.extend_from_slice(&hdr.to_le_bytes()[..3]);
            out.push(byte);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn xxh64_matches_reference_test_vectors() {
        let empty = Xxh64::new().finish();
        assert_eq!(empty, 0xEF46_DB37_51D8_E999);

        let mut h = Xxh64::new();
        h.update(b"hello world");
        assert_eq!(h.finish(), 0x45AB_6734_B21E_6968);

        let mut long = Xxh64::new();
        let data: Vec<u8> = (0..100).map(|i| (i * 37) as u8).collect();
        for chunk in data.chunks(13) {
            long.update(chunk);
        }
        let mut single = Xxh64::new();
        single.update(&data);
        assert_eq!(long.finish(), single.finish());
    }

    #[test]
    fn zstd_raw_and_rle_roundtrip_and_checksum_rejection() {
        let cancel = AtomicBool::new(false);
        let payload = b"fn64 layered native engine pack payload\n".repeat(4000);
        let frame = encode_zstd_raw_frame(&payload);

        let mut decoded = Vec::new();
        let n = decode_zstd_stream(&frame[..], payload.len() as u64, &cancel, &mut |chunk| {
            decoded.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert_eq!(n, payload.len() as u64);
        assert_eq!(decoded, payload);

        // Corrupt the 4-byte XXH64 checksum -> fail closed.
        let mut corrupted = frame.clone();
        *corrupted.last_mut().unwrap() ^= 0x01;
        let mut bad_out = Vec::new();
        let err = decode_zstd_stream(&corrupted[..], payload.len() as u64, &cancel, &mut |c| {
            bad_out.extend_from_slice(c);
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, ArchiveError::ChecksumMismatch), "{err:?}");

        // RLE frame bomb rejected before full allocation.
        let rle = encode_zstd_rle_frame(0x41, 256 * 1024);
        let mut sink = Vec::new();
        let err = decode_zstd_stream(&rle[..], 1024, &cancel, &mut |c| {
            sink.extend_from_slice(c);
            Ok(())
        })
        .unwrap_err();
        assert!(
            matches!(err, ArchiveError::UncompressedSizeOverflow { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn real_zstd_cli_compressed_blocks_decode_across_levels() {
        let Ok(check) = std::process::Command::new("zstd").arg("--version").output() else {
            return;
        };
        if !check.status.success() {
            return;
        }
        let cancel = AtomicBool::new(false);
        // Exercise raw, RLE, Huffman literals (1-stream & 4-stream), FSE predefined,
        // FSE custom, repeat offsets, multi-block (>128 KiB), and XXH64 checksum.
        let mut sample = Vec::new();
        for i in 0..4500u32 {
            sample.extend_from_slice(
                format!("fn64-aot-engine-entry-{i:05}: path=target/release/deps/libfn64_{}.rlib\n", i % 17)
                    .as_bytes(),
            );
        }
        // Add a repetitive RLE-friendly section and a high-entropy section.
        sample.extend_from_slice(&vec![0x5Au8; 16384]);
        let mut lcg = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..16384 {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            sample.push((lcg >> 56) as u8);
        }

        for level in ["-1", "-3", "-9", "-19"] {
            let mut child = std::process::Command::new("zstd")
                .args([level, "--no-check", "-c", "-q"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&sample).unwrap();
            let output_nocheck = child.wait_with_output().unwrap();
            assert!(output_nocheck.status.success());
            let mut dec_nc = Vec::new();
            let n_nc = decode_zstd_stream(
                &output_nocheck.stdout[..],
                sample.len() as u64,
                &cancel,
                &mut |chunk| {
                    dec_nc.extend_from_slice(chunk);
                    Ok(())
                },
            )
            .unwrap_or_else(|e| panic!("zstd {level} --no-check decode failed: {e}"));
            assert_eq!(n_nc, sample.len() as u64);
            if dec_nc != sample {
                let first_diff = dec_nc
                    .iter()
                    .zip(sample.iter())
                    .position(|(a, b)| a != b)
                    .unwrap_or(dec_nc.len().min(sample.len()));
                panic!(
                    "zstd {level} payload mismatch at byte {first_diff} (got {:02x?}, exp {:02x?})",
                    &dec_nc[first_diff..(first_diff + 16).min(dec_nc.len())],
                    &sample[first_diff..(first_diff + 16).min(sample.len())],
                );
            }

            let mut child = std::process::Command::new("zstd")
                .args([level, "--check", "-c", "-q"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&sample).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "zstd {level} failed");

            let mut decoded = Vec::new();
            let n = decode_zstd_stream(
                &output.stdout[..],
                sample.len() as u64,
                &cancel,
                &mut |chunk| {
                    decoded.extend_from_slice(chunk);
                    Ok(())
                },
            )
            .unwrap_or_else(|e| panic!("zstd {level} decode failed: {e}"));
            assert_eq!(n, sample.len() as u64);
            assert_eq!(decoded, sample, "decoded bytes differ for zstd {level}");
        }
    }

    #[test]
    fn safe_tar_rejects_traversal_symlinks_hardlinks_devices_duplicates_and_overflow() {
        let cancel = AtomicBool::new(false);

        // 1. Path traversal (`..`), leading `/`, backslashes, drive letters, mid-path `:`.
        for bad_path in [
            "../escape.txt",
            "sub/../../escape.txt",
            "/etc/passwd",
            r"bin\rustc.exe",
            "C:/windows/win.ini",
            "sub/C:/evil",
            "a/foo:bar",
        ] {
            let mut tb = TarBuilder::new();
            tb.add_file(bad_path, 0o644, b"bad");
            let archive = encode_zstd_raw_frame(&tb.finish());
            let dir = tempfile::tempdir().unwrap();
            let err = extract_tar_zst_safely(&archive[..], dir.path(), 4096, 16, &cancel)
                .unwrap_err();
            assert!(
                matches!(err, ArchiveError::UnsafePath { .. }),
                "path {bad_path:?} got {err:?}"
            );
        }

        // 2. Symlink, hardlink, FIFO rejected.
        {
            let mut tb = TarBuilder::new();
            tb.add_symlink("bin/link", "/etc/passwd");
            let archive = encode_zstd_raw_frame(&tb.finish());
            let dir = tempfile::tempdir().unwrap();
            let err = extract_tar_zst_safely(&archive[..], dir.path(), 4096, 16, &cancel)
                .unwrap_err();
            assert!(matches!(err, ArchiveError::DisallowedEntryType { .. }));
        }
        {
            let mut tb = TarBuilder::new();
            tb.add_hardlink("bin/hard", "bin/real");
            let archive = encode_zstd_raw_frame(&tb.finish());
            let dir = tempfile::tempdir().unwrap();
            let err = extract_tar_zst_safely(&archive[..], dir.path(), 4096, 16, &cancel)
                .unwrap_err();
            assert!(matches!(err, ArchiveError::DisallowedEntryType { .. }));
        }
        {
            let mut tb = TarBuilder::new();
            tb.add_fifo("pipe");
            let archive = encode_zstd_raw_frame(&tb.finish());
            let dir = tempfile::tempdir().unwrap();
            let err = extract_tar_zst_safely(&archive[..], dir.path(), 4096, 16, &cancel)
                .unwrap_err();
            assert!(matches!(err, ArchiveError::DisallowedEntryType { .. }));
        }

        // 3. Duplicate entry rejected.
        {
            let mut tb = TarBuilder::new();
            tb.add_file("engine.json", 0o644, b"{}");
            tb.add_file("engine.json", 0o644, b"{\"evil\":true}");
            let archive = encode_zstd_raw_frame(&tb.finish());
            let dir = tempfile::tempdir().unwrap();
            let err = extract_tar_zst_safely(&archive[..], dir.path(), 4096, 16, &cancel)
                .unwrap_err();
            assert!(matches!(err, ArchiveError::DuplicatePath { .. }));
        }

        // 4. Uncompressed byte overflow rejected.
        {
            let mut tb = TarBuilder::new();
            tb.add_file("big.bin", 0o644, &vec![0xAB; 500]);
            let archive = encode_zstd_raw_frame(&tb.finish());
            let dir = tempfile::tempdir().unwrap();
            let err = extract_tar_zst_safely(&archive[..], dir.path(), 400, 16, &cancel)
                .unwrap_err();
            assert!(matches!(err, ArchiveError::UncompressedSizeOverflow { .. }));
        }
    }
}
