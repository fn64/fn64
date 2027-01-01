//! Clean-room RFC 8878 Zstandard streaming decoder for Presentation-only
//! community `.rtz` / `.zip` texture packs (ZIP compression method 93).
//!
//! Ported from fn64's own clean-room RFC 8878 decoder in
//! `crates/fn64-shell/src/aot_manager/zstd_tar.rs` (zero external dependencies,
//! zero `unsafe`, hard streaming byte cap enforcement, XXH64 content checksum
//! verification).

use std::io::{self, Read};

use super::TexturePackError;

/// Maximum Zstandard window size admitted for texture pack entries (128 MiB).
const MAX_ZSTD_WINDOW_BYTES: usize = 128 * 1024 * 1024;
/// Maximum single Zstandard block decompressed size (128 KiB per RFC 8878).
const MAX_ZSTD_BLOCK_BYTES: usize = 128 * 1024;
/// Maximum skippable frame payload tolerated in a Zstandard stream (1 MiB).
const MAX_SKIPPABLE_FRAME_BYTES: u32 = 1024 * 1024;

const ZSTD_MAGIC: u32 = 0xFD2F_B528;
const ZSTD_SKIPPABLE_MIN: u32 = 0x184D_2A50;
const ZSTD_SKIPPABLE_MAX: u32 = 0x184D_2A5F;

fn zstd_err(msg: impl Into<String>) -> TexturePackError {
    TexturePackError::ZipArchive(format!("zstd: {}", msg.into()))
}

/// Decompress a complete Zstandard stream (one or more frames) into a `Vec<u8>`,
/// enforcing a hard `max_output_bytes` streaming cap and verifying any RFC 8878
/// XXH64 content checksum.
pub(crate) fn decode_zstd_to_vec<R: Read>(
    reader: R,
    max_output_bytes: u64,
) -> Result<Vec<u8>, TexturePackError> {
    let mut out = Vec::new();
    decode_zstd_stream(reader, max_output_bytes, None, &mut |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

/// Decompress at most `max_prefix_bytes` from a Zstandard stream for fast header
/// preflighting during pack staging without inflating entire multi-MB textures.
pub(crate) fn decode_zstd_prefix<R: Read>(
    reader: R,
    max_prefix_bytes: usize,
    max_frame_bytes: u64,
) -> Result<Vec<u8>, TexturePackError> {
    let mut out = Vec::with_capacity(max_prefix_bytes);
    decode_zstd_stream(
        reader,
        max_frame_bytes,
        Some(max_prefix_bytes),
        &mut |chunk| {
            let need = max_prefix_bytes.saturating_sub(out.len());
            if need > 0 {
                out.extend_from_slice(&chunk[..chunk.len().min(need)]);
            }
            Ok(())
        },
    )?;
    Ok(out)
}

fn decode_zstd_stream<R, F>(
    mut reader: R,
    max_output_bytes: u64,
    stop_after_bytes: Option<usize>,
    on_output: &mut F,
) -> Result<u64, TexturePackError>
where
    R: Read,
    F: FnMut(&[u8]) -> Result<(), TexturePackError>,
{
    let mut total_out = 0u64;
    let mut saw_frame = false;

    loop {
        if let Some(limit) = stop_after_bytes {
            if total_out >= limit as u64 {
                return Ok(total_out);
            }
        }
        let Some(magic) = read_u32_le_opt(&mut reader)? else {
            break;
        };
        if (ZSTD_SKIPPABLE_MIN..=ZSTD_SKIPPABLE_MAX).contains(&magic) {
            let skip_len = read_u32_le(&mut reader)?;
            if skip_len > MAX_SKIPPABLE_FRAME_BYTES {
                return Err(zstd_err(format!(
                    "skippable frame size {skip_len} exceeds limit"
                )));
            }
            skip_exact(&mut reader, u64::from(skip_len))?;
            saw_frame = true;
            continue;
        }
        if magic != ZSTD_MAGIC {
            return Err(zstd_err(format!("invalid magic 0x{magic:08x}")));
        }
        saw_frame = true;
        let stop_rem = stop_after_bytes.map(|l| (l as u64).saturating_sub(total_out));
        let frame_out = decode_zstd_frame(
            &mut reader,
            max_output_bytes.saturating_sub(total_out),
            stop_rem,
            on_output,
        )?;
        total_out = total_out.saturating_add(frame_out);
    }

    if !saw_frame {
        return Err(zstd_err("empty stream"));
    }
    Ok(total_out)
}

fn read_u8<R: Read>(r: &mut R) -> Result<u8, TexturePackError> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            zstd_err("unexpected EOF")
        } else {
            zstd_err(e.to_string())
        }
    })?;
    Ok(b[0])
}

fn read_exact_zstd<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<(), TexturePackError> {
    r.read_exact(buf).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            zstd_err("unexpected EOF")
        } else {
            zstd_err(e.to_string())
        }
    })
}

fn read_u32_le<R: Read>(r: &mut R) -> Result<u32, TexturePackError> {
    let mut b = [0u8; 4];
    read_exact_zstd(r, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u32_le_opt<R: Read>(r: &mut R) -> Result<Option<u32>, TexturePackError> {
    let mut b = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        match r.read(&mut b[filled..]).map_err(|e| zstd_err(e.to_string()))? {
            0 => {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(zstd_err("truncated frame magic at end of stream"));
            }
            n => filled += n,
        }
    }
    Ok(Some(u32::from_le_bytes(b)))
}

fn skip_exact<R: Read>(r: &mut R, mut remaining: u64) -> Result<(), TexturePackError> {
    let mut buf = [0u8; 4096];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        read_exact_zstd(r, &mut buf[..want])?;
        remaining -= want as u64;
    }
    Ok(())
}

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
            let keep = self.cap.saturating_sub(data.len());
            let start = self.buf.len().saturating_sub(keep);
            self.buf.drain(..start);
        }
        self.buf.extend_from_slice(data);
    }

    fn copy_match(
        &mut self,
        offset: usize,
        len: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), TexturePackError> {
        if offset == 0 || offset > self.buf.len() || offset > self.cap {
            return Err(zstd_err(format!(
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
    stop_after_bytes: Option<u64>,
    on_output: &mut F,
) -> Result<u64, TexturePackError>
where
    R: Read,
    F: FnMut(&[u8]) -> Result<(), TexturePackError>,
{
    let fhd = read_u8(reader)?;
    let fcs_flag = (fhd >> 6) & 3;
    let single_segment = (fhd >> 5) & 1 != 0;
    let reserved_bit = (fhd >> 3) & 1;
    let has_checksum = (fhd >> 2) & 1 != 0;
    let dict_id_flag = fhd & 3;

    if reserved_bit != 0 {
        return Err(zstd_err("non-zero reserved bit in frame header"));
    }
    if dict_id_flag != 0 {
        return Err(zstd_err("external Zstandard dictionaries are not supported"));
    }

    let window_size_u64 = if !single_segment {
        let wd = read_u8(reader)?;
        let exponent = (wd >> 3) as u32;
        let mantissa = u64::from(wd & 7);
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
            return Err(zstd_err(format!(
                "frame content size {expected_len} exceeds cap {max_frame_bytes}"
            )));
        }
    }

    let effective_window = if single_segment {
        fcs.unwrap_or(0)
    } else {
        window_size_u64
    };
    if effective_window > MAX_ZSTD_WINDOW_BYTES as u64 {
        return Err(zstd_err(format!(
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
    let mut hasher = (has_checksum && stop_after_bytes.is_none()).then(Xxh64::new);

    let mut frame_total = 0u64;
    let mut block_in = Vec::new();
    let mut block_out = Vec::new();
    let mut stopped_early = false;

    loop {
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
                if block_size > block_max {
                    return Err(zstd_err(format!(
                        "raw block size {block_size} exceeds block max {block_max}"
                    )));
                }
                if frame_total.saturating_add(block_size as u64) > max_frame_bytes {
                    return Err(zstd_err(format!(
                        "decompressed output exceeds cap {max_frame_bytes}"
                    )));
                }
                block_out.resize(block_size, 0);
                read_exact_zstd(reader, &mut block_out)?;
                history.push_slice(&block_out);
            }
            1 => {
                if block_size > block_max {
                    return Err(zstd_err(format!(
                        "RLE block size {block_size} exceeds block max {block_max}"
                    )));
                }
                if frame_total.saturating_add(block_size as u64) > max_frame_bytes {
                    return Err(zstd_err(format!(
                        "decompressed output exceeds cap {max_frame_bytes}"
                    )));
                }
                let byte = read_u8(reader)?;
                block_out.resize(block_size, byte);
                history.push_slice(&block_out);
            }
            2 => {
                if block_size > block_max {
                    return Err(zstd_err(format!(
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
            _ => return Err(zstd_err("reserved block type 3")),
        }

        frame_total = frame_total.saturating_add(block_out.len() as u64);
        if frame_total > max_frame_bytes {
            return Err(zstd_err(format!(
                "decompressed output exceeds cap {max_frame_bytes}"
            )));
        }
        if let Some(ref mut h) = hasher {
            h.update(&block_out);
        }
        if !block_out.is_empty() {
            on_output(&block_out)?;
        }
        if let Some(stop_lim) = stop_after_bytes {
            if frame_total >= stop_lim {
                stopped_early = true;
                break;
            }
        }
        if last_block {
            break;
        }
    }

    if !stopped_early {
        if let Some(expected_len) = fcs {
            if frame_total != expected_len {
                return Err(zstd_err(format!(
                    "frame content size mismatch: decoded {frame_total}, header declared {expected_len}"
                )));
            }
        }
        if let Some(h) = hasher {
            let expected_sum = read_u32_le(reader)?;
            let actual_sum = (h.finish() & 0xFFFF_FFFF) as u32;
            if actual_sum != expected_sum {
                return Err(zstd_err("content checksum mismatch"));
            }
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
) -> Result<(), TexturePackError> {
    let (literals, seq_input) = decode_literals_section(input, huff_table)?;
    if seq_input.is_empty() {
        return Err(zstd_err("compressed block missing sequences section"));
    }

    let (num_sequences, mut pos) = parse_num_sequences(seq_input)?;
    if num_sequences == 0 {
        if pos != seq_input.len() {
            return Err(zstd_err("trailing bytes after 0-sequence block"));
        }
        if literals.len() > max_block_out {
            return Err(zstd_err(format!(
                "block output exceeds cap {max_block_out}"
            )));
        }
        out.extend_from_slice(&literals);
        history.push_slice(&literals);
        return Ok(());
    }

    if pos >= seq_input.len() {
        return Err(zstd_err("missing sequence compression modes byte"));
    }
    let modes = seq_input[pos];
    pos += 1;
    if (modes & 0x03) != 0 {
        return Err(zstd_err("non-zero reserved bits in sequence modes byte"));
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
            return Err(zstd_err(format!(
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
            let ll_add = bits.read_bits(ll_entry.num_bits)? as usize;
            let ml_add = bits.read_bits(ml_entry.num_bits)? as usize;
            let of_add = bits.read_bits(of_entry.num_bits)? as usize;
            ll_state = ll_entry.baseline + ll_add;
            ml_state = ml_entry.baseline + ml_add;
            of_state = of_entry.baseline + of_add;
        }

        if lit_cursor.saturating_add(lit_len) > literals.len() {
            return Err(zstd_err("sequence literal length exceeds literals buffer"));
        }
        let next_out_len = out
            .len()
            .saturating_add(lit_len)
            .saturating_add(match_len);
        if next_out_len > max_block_out {
            return Err(zstd_err(format!(
                "block output exceeds cap {max_block_out}"
            )));
        }

        if lit_len > 0 {
            let slice = &literals[lit_cursor..lit_cursor + lit_len];
            out.extend_from_slice(slice);
            history.push_slice(slice);
            lit_cursor += lit_len;
        }

        let offset = resolve_repeat_offset(offset_val, lit_len, rep_offsets)?;
        history.copy_match(offset, match_len, out)?;
    }

    if bits.bits_remaining() != 0 {
        return Err(zstd_err(format!(
            "unconsumed {} bits in sequences bitstream",
            bits.bits_remaining()
        )));
    }

    let trailing = &literals[lit_cursor..];
    if out.len().saturating_add(trailing.len()) > max_block_out {
        return Err(zstd_err(format!(
            "block output exceeds cap {max_block_out}"
        )));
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
) -> Result<usize, TexturePackError> {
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
                let offset = rep[0]
                    .checked_sub(1)
                    .ok_or_else(|| zstd_err("repeat offset underflow"))?;
                if offset == 0 {
                    return Err(zstd_err("zero repeat offset"));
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

fn parse_num_sequences(data: &[u8]) -> Result<(usize, usize), TexturePackError> {
    let b0 = *data
        .first()
        .ok_or_else(|| zstd_err("missing sequence count"))?;
    if b0 == 0 {
        Ok((0, 1))
    } else if b0 < 128 {
        Ok((b0 as usize, 1))
    } else if b0 < 255 {
        let b1 = *data
            .get(1)
            .ok_or_else(|| zstd_err("truncated 2-byte sequence count"))?;
        Ok(((((b0 as usize) - 128) << 8) + (b1 as usize), 2))
    } else {
        if data.len() < 3 {
            return Err(zstd_err("truncated 3-byte sequence count"));
        }
        let n = (data[1] as usize) + ((data[2] as usize) << 8) + 0x7F00;
        Ok((n, 3))
    }
}

fn decode_literals_section<'a>(
    input: &'a [u8],
    huff_slot: &mut Option<HuffmanTable>,
) -> Result<(Vec<u8>, &'a [u8]), TexturePackError> {
    let b0 = *input
        .first()
        .ok_or_else(|| zstd_err("empty compressed block"))?;
    let lit_type = b0 & 3;
    let size_format = (b0 >> 2) & 3;

    match lit_type {
        0 | 1 => {
            let (regen_size, hdr_len) = match size_format {
                0 | 2 => ((b0 >> 3) as usize, 1),
                1 => {
                    let b1 = *input
                        .get(1)
                        .ok_or_else(|| zstd_err("truncated literals header"))?;
                    (((b0 >> 4) as usize) | ((b1 as usize) << 4), 2)
                }
                3 => {
                    if input.len() < 3 {
                        return Err(zstd_err("truncated 3-byte literals header"));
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
                return Err(zstd_err(format!(
                    "literals size {regen_size} exceeds block maximum"
                )));
            }
            if lit_type == 0 {
                let end = hdr_len + regen_size;
                if end > input.len() {
                    return Err(zstd_err("raw literals truncated"));
                }
                Ok((input[hdr_len..end].to_vec(), &input[end..]))
            } else {
                let byte = *input
                    .get(hdr_len)
                    .ok_or_else(|| zstd_err("RLE literal byte missing"))?;
                Ok((vec![byte; regen_size], &input[hdr_len + 1..]))
            }
        }
        2 | 3 => {
            let (streams, regen_size, comp_size, hdr_len) = match size_format {
                0 => {
                    if input.len() < 3 {
                        return Err(zstd_err("truncated compressed literals header"));
                    }
                    let v = (u32::from(b0)
                        | (u32::from(input[1]) << 8)
                        | (u32::from(input[2]) << 16))
                        >> 4;
                    (1usize, (v & 0x3FF) as usize, ((v >> 10) & 0x3FF) as usize, 3)
                }
                1 => {
                    if input.len() < 3 {
                        return Err(zstd_err("truncated compressed literals header"));
                    }
                    let v = (u32::from(b0)
                        | (u32::from(input[1]) << 8)
                        | (u32::from(input[2]) << 16))
                        >> 4;
                    (4usize, (v & 0x3FF) as usize, ((v >> 10) & 0x3FF) as usize, 3)
                }
                2 => {
                    if input.len() < 4 {
                        return Err(zstd_err("truncated compressed literals header"));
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
                        return Err(zstd_err("truncated compressed literals header"));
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
                return Err(zstd_err(format!(
                    "compressed literals regen size {regen_size} exceeds block max"
                )));
            }
            let end = hdr_len + comp_size;
            if end > input.len() {
                return Err(zstd_err("compressed literals truncated"));
            }
            let payload = &input[hdr_len..end];
            let stream_data = if lit_type == 2 {
                let (table, used) = HuffmanTable::parse(payload)?;
                *huff_slot = Some(table);
                &payload[used..]
            } else {
                payload
            };
            let table = huff_slot
                .as_ref()
                .ok_or_else(|| zstd_err("treeless literals without prior Huffman table"))?;
            let decoded = if streams == 1 {
                let mut out = Vec::with_capacity(regen_size);
                table.decode_stream(stream_data, regen_size, &mut out)?;
                out
            } else {
                if stream_data.len() < 6 {
                    return Err(zstd_err("4-stream Huffman literals missing jump table"));
                }
                let s1 = u16::from_le_bytes([stream_data[0], stream_data[1]]) as usize;
                let s2 = u16::from_le_bytes([stream_data[2], stream_data[3]]) as usize;
                let s3 = u16::from_le_bytes([stream_data[4], stream_data[5]]) as usize;
                let data = &stream_data[6..];
                if s1 + s2 + s3 > data.len() {
                    return Err(zstd_err("4-stream Huffman jump table out of bounds"));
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
                return Err(zstd_err(format!(
                    "Huffman literals decoded {} bytes, expected {regen_size}",
                    decoded.len()
                )));
            }
            Ok((decoded, &input[end..]))
        }
        _ => unreachable!(),
    }
}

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

    fn consume(&mut self, bits: usize) -> Result<(), TexturePackError> {
        let next = self.bit_pos.saturating_add(bits);
        if next > self.data.len().saturating_mul(8) {
            return Err(zstd_err("FSE table header truncated"));
        }
        self.bit_pos = next;
        Ok(())
    }

    fn bytes_consumed(&self) -> usize {
        self.bit_pos.div_ceil(8)
    }
}

struct ReverseBitReader<'a> {
    data: &'a [u8],
    bits_left: usize,
}

impl<'a> ReverseBitReader<'a> {
    fn new(data: &'a [u8]) -> Result<Self, TexturePackError> {
        let last = *data
            .last()
            .ok_or_else(|| zstd_err("empty reverse bitstream"))?;
        if last == 0 {
            return Err(zstd_err("missing sentinel bit in reverse bitstream"));
        }
        let leading_zeros = last.leading_zeros() as usize;
        let bits_left = data.len() * 8 - leading_zeros - 1;
        Ok(Self { data, bits_left })
    }

    fn bits_remaining(&self) -> usize {
        self.bits_left
    }

    fn read_bits(&mut self, count: u8) -> Result<u32, TexturePackError> {
        let n = count as usize;
        if n == 0 {
            return Ok(0);
        }
        if n > self.bits_left || n > 32 {
            return Err(zstd_err(format!(
                "reverse bitstream underflow: requested {n} bits, have {}",
                self.bits_left
            )));
        }
        self.bits_left -= n;
        Ok(self.extract_bits(self.bits_left, n))
    }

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

    fn entry(&self, state: usize) -> Result<FseEntry, TexturePackError> {
        self.entries.get(state).copied().ok_or_else(|| {
            zstd_err(format!(
                "FSE state {state} out of table bounds ({})",
                self.entries.len()
            ))
        })
    }

    fn from_distribution(
        counts: &[i16],
        accuracy_log: u8,
        max_log: u8,
    ) -> Result<Self, TexturePackError> {
        if accuracy_log > max_log {
            return Err(zstd_err(format!(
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
                    return Err(zstd_err("FSE distribution overflow"));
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
            return Err(zstd_err("FSE symbol distribution did not sum to table size"));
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
    ) -> Result<(Self, usize), TexturePackError> {
        let mut reader = ForwardBitReader::new(data);
        let accuracy_log = ((reader.peek_u32() & 0xF) as u8) + 5;
        reader.consume(4)?;
        if accuracy_log > max_log {
            return Err(zstd_err(format!(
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
            return Err(zstd_err(format!(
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
) -> Result<&'a FseTable, TexturePackError> {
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
            let sym = *data
                .get(*pos)
                .ok_or_else(|| zstd_err("truncated RLE sequence symbol"))?;
            *pos += 1;
            if (sym as usize) > max_symbol {
                return Err(zstd_err(format!(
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
        3 => slot
            .as_ref()
            .ok_or_else(|| zstd_err("repeat FSE mode without prior table")),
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
    fn parse(data: &[u8]) -> Result<(Self, usize), TexturePackError> {
        let header_byte = *data
            .first()
            .ok_or_else(|| zstd_err("empty Huffman header"))?;
        let (mut weights, consumed) = if header_byte >= 128 {
            let num_weights = (header_byte - 127) as usize;
            let byte_len = num_weights.div_ceil(2);
            if 1 + byte_len > data.len() {
                return Err(zstd_err("direct Huffman weights truncated"));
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
                return Err(zstd_err("FSE Huffman weights truncated"));
            }
            let payload = &data[1..1 + comp_len];
            let (fse, hdr_used) = FseTable::parse(payload, 12, 6)?;
            if hdr_used >= payload.len() {
                return Err(zstd_err("FSE Huffman weights missing bitstream"));
            }
            let mut bits = ReverseBitReader::new(&payload[hdr_used..])?;
            let mut state1 = bits.read_bits(fse.accuracy_log)? as usize;
            let mut state2 = bits.read_bits(fse.accuracy_log)? as usize;
            let mut weights = Vec::with_capacity(256);
            loop {
                if weights.len() >= 255 {
                    return Err(zstd_err("too many Huffman weights (> 255)"));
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
                    return Err(zstd_err("too many Huffman weights (> 255)"));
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
            return Err(zstd_err("invalid Huffman weight count"));
        }

        let mut weight_sum = 0u32;
        for &w in &weights {
            if w > 11 {
                return Err(zstd_err(format!("Huffman weight {w} exceeds 11")));
            }
            if w > 0 {
                weight_sum = weight_sum.saturating_add(1u32 << (w - 1));
            }
        }
        if weight_sum == 0 {
            return Err(zstd_err("all Huffman weights are zero"));
        }
        let max_bits = ((32 - weight_sum.leading_zeros()) as u8).max(1);
        if max_bits > 11 {
            return Err(zstd_err(format!("Huffman max_bits {max_bits} exceeds 11")));
        }
        let total = 1u32 << max_bits;
        let left = total
            .checked_sub(weight_sum)
            .ok_or_else(|| zstd_err("Huffman weight sum overflow"))?;
        if left == 0 || !left.is_power_of_two() {
            return Err(zstd_err(format!(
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
            return Err(zstd_err("Huffman table did not fill power-of-two slots"));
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
    ) -> Result<(), TexturePackError> {
        let mut bits = ReverseBitReader::new(data)?;
        for _ in 0..expected_len {
            let peek = bits.peek_bits_padded(self.max_bits) as usize;
            let entry = self.entries[peek];
            if entry.num_bits == 0 || (entry.num_bits as usize) > bits.bits_remaining() {
                return Err(zstd_err("Huffman literal bitstream underflow"));
            }
            let _ = bits.read_bits(entry.num_bits)?;
            out.push(entry.symbol);
        }
        if bits.bits_remaining() != 0 {
            return Err(zstd_err(format!(
                "Huffman literal stream has {} trailing bits",
                bits.bits_remaining()
            )));
        }
        Ok(())
    }
}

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

/// Minimal clean-room RFC 8878 single-frame raw-block Zstd encoder for tests.
#[cfg(test)]
pub(crate) fn encode_zstd_raw_frame_for_test(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&ZSTD_MAGIC.to_le_bytes());
    // Frame_Header_Descriptor: single_segment=1 (bit 5), fcs_flag=2 (4-byte FCS), checksum=1 (bit 2)
    out.push(0b1010_0100);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    if payload.is_empty() {
        // Last raw block of size 0
        out.extend_from_slice(&[1, 0, 0]);
    } else {
        let chunks: Vec<&[u8]> = payload.chunks(MAX_ZSTD_BLOCK_BYTES).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let last = u32::from(i + 1 == chunks.len());
            let hdr = last | ((chunk.len() as u32) << 3);
            out.push((hdr & 0xFF) as u8);
            out.push(((hdr >> 8) & 0xFF) as u8);
            out.push(((hdr >> 16) & 0xFF) as u8);
            out.extend_from_slice(chunk);
        }
    }
    let mut hasher = Xxh64::new();
    hasher.update(payload);
    let checksum = (hasher.finish() & 0xFFFF_FFFF) as u32;
    out.extend_from_slice(&checksum.to_le_bytes());
    out
}
