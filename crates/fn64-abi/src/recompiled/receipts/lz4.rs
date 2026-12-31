//! Raw compressed blocks emitted by libdragon's `n64elfcompress` tool:
//! - Level 1: LZ4 raw block (<https://github.com/lz4/lz4/blob/v1.10.0/doc/lz4_Block_format.md>)
//! - Level 2: aPLib raw block (libdragon Unlicense `src/compress/aplib_dec.c`)
//! - Level 3: Shrinkler forward range-coded block (libdragon Unlicense `src/compress/shrinkler_dec.c`)

use sha2::{Digest, Sha256};

/// Compression algorithm selected by a libdragon `PT_N64_DECOMP` segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfCompression {
    Lz4,
    Aplib,
    Shrinkler,
}

/// Only a bounded block decoder can produce these bytes. Bootstrap verifies
/// their source against its own cartridge before admitting them as executable
/// memory.
#[derive(Debug, PartialEq, Eq)]
pub struct Lz4RomBlock {
    pub(super) source_len: u32,
    pub(super) source_sha256: [u8; 32],
    codec: ElfCompression,
    bytes: Vec<u8>,
}

impl Lz4RomBlock {
    /// Decode one independent level-1 LZ4 block. The ELF memory size includes
    /// any BSS and is therefore an upper bound, not the expected output length.
    pub fn decode(source: &[u8], limit: usize) -> Option<Self> {
        Self::decode_with(ElfCompression::Lz4, source, limit)
    }

    /// Decode one level-2 aPLib block within `limit` output bytes.
    pub fn decode_aplib(source: &[u8], limit: usize) -> Option<Self> {
        Self::decode_with(ElfCompression::Aplib, source, limit)
    }

    /// Decode one level-3 Shrinkler block within `limit` output bytes.
    pub fn decode_shrinkler(source: &[u8], limit: usize) -> Option<Self> {
        Self::decode_with(ElfCompression::Shrinkler, source, limit)
    }

    /// Decode one compressed ELF segment block using `codec` within `limit`.
    pub fn decode_with(codec: ElfCompression, source: &[u8], limit: usize) -> Option<Self> {
        if source.len() > fn64_cpu_runtime::RDRAM_LEN || limit > fn64_cpu_runtime::RDRAM_LEN {
            return None;
        }
        let bytes = match codec {
            ElfCompression::Lz4 => decode_lz4_bytes(source, limit)?,
            ElfCompression::Aplib => decode_aplib_bytes(source, limit)?,
            ElfCompression::Shrinkler => decode_shrinkler_bytes(source, limit)?,
        };
        Some(Self {
            source_len: source.len() as u32,
            source_sha256: Sha256::digest(source).into(),
            codec,
            bytes,
        })
    }

    pub fn codec(&self) -> ElfCompression {
        self.codec
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

fn decode_lz4_bytes(source: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut input = source;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(limit).ok()?;
    let mut last_match = None;
    loop {
        let token = *input.split_off_first()?;
        let literals = length(&mut input, token >> 4)?;
        if bytes.len().checked_add(literals)? > limit {
            return None;
        }
        bytes.extend_from_slice(input.split_off(..literals)?);
        if input.is_empty() {
            if bytes.is_empty()
                || token & 15 != 0
                || last_match.is_some_and(|start| literals < 5 || bytes.len() - start < 12)
            {
                return None;
            }
            break;
        }

        let distance = usize::from(u16::from_le_bytes(input.split_off(..2)?.try_into().ok()?));
        if distance == 0 || distance > bytes.len() {
            return None;
        }
        let count = length(&mut input, token & 15)?.checked_add(4)?;
        if bytes.len().checked_add(count)? > limit {
            return None;
        }
        last_match = Some(bytes.len());
        // A match may read bytes written earlier in that same match.
        for _ in 0..count {
            bytes.push(bytes[bytes.len() - distance]);
        }
    }
    Some(bytes)
}

fn length(input: &mut &[u8], nibble: u8) -> Option<usize> {
    let mut len = usize::from(nibble);
    if nibble == 15 {
        loop {
            let extra = *input.split_off_first()?;
            len = len.checked_add(usize::from(extra))?;
            if extra != 255 {
                break;
            }
        }
    }
    Some(len)
}

struct AplibReader<'a> {
    source: &'a [u8],
    cursor: usize,
    cc: u8,
    shift: i8,
}

impl<'a> AplibReader<'a> {
    fn new(source: &'a [u8]) -> Self {
        Self {
            source,
            cursor: 0,
            cc: 0,
            shift: -1,
        }
    }

    fn read_byte(&mut self) -> Option<u8> {
        let byte = *self.source.get(self.cursor)?;
        self.cursor += 1;
        Some(byte)
    }

    fn read_bit(&mut self) -> Option<u8> {
        if self.shift < 0 {
            self.cc = self.read_byte()?;
            self.shift = 7;
        }
        let bit = (self.cc >> self.shift) & 1;
        self.shift -= 1;
        Some(bit)
    }

    fn read_gamma2(&mut self) -> Option<usize> {
        let mut value: usize = 1;
        loop {
            if value >= (1 << 24) {
                return None;
            }
            value = (value << 1) | usize::from(self.read_bit()?);
            if self.read_bit()? == 0 {
                break;
            }
        }
        Some(value)
    }
}

fn copy_backref(bytes: &mut Vec<u8>, offset: usize, count: usize, limit: usize) -> Option<()> {
    if offset == 0 || offset > bytes.len() || bytes.len().checked_add(count)? > limit {
        return None;
    }
    for _ in 0..count {
        bytes.push(bytes[bytes.len() - offset]);
    }
    Some(())
}

/// Pure safe Rust aPLib decompressor matching libdragon's level-2
/// `src/compress/aplib_dec.c` (Unlicense).
fn decode_aplib_bytes(source: &[u8], limit: usize) -> Option<Vec<u8>> {
    const MINMATCH3_OFFSET: usize = 1_280;
    const MINMATCH4_OFFSET: usize = 32_000;

    if source.is_empty() || limit == 0 {
        return None;
    }
    let mut reader = AplibReader::new(source);
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(limit).ok()?;
    let mut nlit: usize = 3;
    let mut match_off: usize = 0;

    // First byte is always an unconditional literal.
    bytes.push(reader.read_byte()?);
    loop {
        if reader.read_bit()? == 0 {
            if bytes.len() >= limit {
                return None;
            }
            bytes.push(reader.read_byte()?);
            nlit = 3;
            continue;
        }
        if reader.read_bit()? == 0 {
            let gamma = reader.read_gamma2()?;
            let match_len = if gamma >= nlit {
                let off_hi = gamma - nlit;
                match_off = off_hi
                    .checked_shl(8)?
                    .checked_add(usize::from(reader.read_byte()?))?;
                let mut len = reader.read_gamma2()?;
                if match_off < 128 || match_off >= MINMATCH4_OFFSET {
                    len = len.checked_add(2)?;
                } else if match_off >= MINMATCH3_OFFSET {
                    len = len.checked_add(1)?;
                }
                len
            } else {
                reader.read_gamma2()?
            };
            copy_backref(&mut bytes, match_off, match_len, limit)?;
            nlit = 2;
        } else if reader.read_bit()? == 0 {
            let cmd = reader.read_byte()?;
            if cmd == 0 {
                break;
            }
            match_off = usize::from(cmd >> 1);
            let match_len = 2 + usize::from(cmd & 1);
            copy_backref(&mut bytes, match_off, match_len, limit)?;
            nlit = 2;
        } else {
            let mut off4 = 0usize;
            for _ in 0..4 {
                off4 = (off4 << 1) | usize::from(reader.read_bit()?);
            }
            if bytes.len() >= limit {
                return None;
            }
            if off4 == 0 {
                bytes.push(0);
            } else {
                if off4 > bytes.len() {
                    return None;
                }
                bytes.push(bytes[bytes.len() - off4]);
            }
            nlit = 3;
        }
    }
    if bytes.is_empty() || reader.cursor != source.len() {
        return None;
    }
    Some(bytes)
}

const SHRINKLER_NUM_SINGLE_CONTEXTS: usize = 1;
const SHRINKLER_NUM_CONTEXTS: usize = SHRINKLER_NUM_SINGLE_CONTEXTS + 4 * 256;

struct ShrinklerDecoder<'a> {
    source: &'a [u8],
    pos: usize,
    zero_refills: u8,
    contexts: [u16; SHRINKLER_NUM_CONTEXTS],
    interval_size: u32,
    interval_value: u64,
    bits_left: u32,
}

impl<'a> ShrinklerDecoder<'a> {
    const ADJUST_SHIFT: u32 = 4;
    const CONTEXT_REPEATED: usize = 0;
    const CONTEXT_KIND_BASE: usize = SHRINKLER_NUM_SINGLE_CONTEXTS;
    const CONTEXT_GROUP_OFFSET: usize = SHRINKLER_NUM_SINGLE_CONTEXTS + (2 << 8);
    const CONTEXT_GROUP_LENGTH: usize = SHRINKLER_NUM_SINGLE_CONTEXTS + (3 << 8);

    fn new(source: &'a [u8]) -> Option<Self> {
        if source.len() < 4 {
            return None;
        }
        let first = u32::from_be_bytes([source[0], source[1], source[2], source[3]]);
        Some(Self {
            source,
            pos: 4,
            zero_refills: 0,
            contexts: [0x8000; SHRINKLER_NUM_CONTEXTS],
            interval_size: 0x8000,
            interval_value: u64::from(first) << 31,
            bits_left: 1,
        })
    }

    fn refill_word(&mut self) -> Option<u32> {
        if self.pos >= self.source.len() {
            // The range decoder can shift out up to 48 buffered lookahead bits
            // while decoding the final EOF marker, so cap zero-padded trailing
            // refills at two 32-bit words.
            if self.zero_refills >= 2 {
                return None;
            }
            self.zero_refills += 1;
        }
        let mut buf = [0u8; 4];
        for (i, slot) in buf.iter_mut().enumerate() {
            if let Some(&byte) = self.source.get(self.pos + i) {
                *slot = byte;
            }
        }
        self.pos += 4;
        Some(u32::from_be_bytes(buf))
    }

    fn decode_bit(&mut self, ctx_idx: usize) -> Option<u32> {
        while self.interval_size < 0x8000 {
            if self.bits_left == 0 {
                let word = self.refill_word()?;
                self.interval_value |= u64::from(word);
                self.bits_left = 32;
            }
            self.bits_left -= 1;
            self.interval_size <<= 1;
            self.interval_value <<= 1;
        }
        let prob = u32::from(*self.contexts.get(ctx_idx)?);
        let iv = (self.interval_value >> 48) as u32;
        let threshold = (self.interval_size * prob) >> 16;
        if iv >= threshold {
            self.interval_value -= u64::from(threshold) << 48;
            self.interval_size -= threshold;
            self.contexts[ctx_idx] = (prob - (prob >> Self::ADJUST_SHIFT)) as u16;
            Some(0)
        } else {
            self.interval_size = threshold;
            self.contexts[ctx_idx] =
                (prob + (0xffff >> Self::ADJUST_SHIFT) - (prob >> Self::ADJUST_SHIFT)) as u16;
            Some(1)
        }
    }

    fn decode_number(&mut self, base_ctx: usize) -> Option<usize> {
        let mut bits = 0usize;
        loop {
            if bits > 24 {
                return None;
            }
            if self.decode_bit(base_ctx + bits * 2 + 2)? == 0 {
                break;
            }
            bits += 1;
        }
        let mut number = 1usize;
        for bit_idx in (0..=bits).rev() {
            let bit = self.decode_bit(base_ctx + bit_idx * 2 + 1)?;
            number = (number << 1) | (bit as usize);
        }
        Some(number)
    }
}

/// Pure safe Rust Shrinkler decompressor matching libdragon's level-3
/// `src/compress/shrinkler_dec.c` (Unlicense, forward coding, parity mask 1).
fn decode_shrinkler_bytes(source: &[u8], limit: usize) -> Option<Vec<u8>> {
    if limit == 0 {
        return None;
    }
    let mut dec = ShrinklerDecoder::new(source)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(limit).ok()?;
    let mut is_ref = false;
    let mut prev_was_ref = false;
    let mut offset = 0usize;

    loop {
        if is_ref {
            let repeated = if !prev_was_ref {
                dec.decode_bit(ShrinklerDecoder::CONTEXT_REPEATED)? != 0
            } else {
                false
            };
            if !repeated {
                offset = dec
                    .decode_number(ShrinklerDecoder::CONTEXT_GROUP_OFFSET)?
                    .checked_sub(2)?;
                if offset == 0 {
                    break;
                }
            }
            let length = dec.decode_number(ShrinklerDecoder::CONTEXT_GROUP_LENGTH)?;
            copy_backref(&mut bytes, offset, length, limit)?;
            prev_was_ref = true;
        } else {
            if bytes.len() >= limit {
                return None;
            }
            let parity = bytes.len() & 1;
            let mut ctx = 1usize;
            for _ in 0..8 {
                let bit = dec.decode_bit(
                    ShrinklerDecoder::CONTEXT_KIND_BASE + ((parity << 8) | ctx),
                )?;
                ctx = (ctx << 1) | (bit as usize);
            }
            bytes.push(ctx as u8);
            prev_was_ref = false;
        }
        let parity = bytes.len() & 1;
        is_ref = dec.decode_bit(ShrinklerDecoder::CONTEXT_KIND_BASE + (parity << 8))? != 0;
    }

    if bytes.is_empty() || dec.pos < source.len() {
        return None;
    }
    Some(bytes)
}
