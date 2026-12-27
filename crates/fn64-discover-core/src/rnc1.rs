//! Bounded clean-room materialization of RNC method 1 compressed streams.
//!
//! The caller supplies the exact source slice and start cursor. This module
//! never scans for a signature, validates header geometry and both stored
//! CRC-16 checksums (packed and unpacked), enforces explicit resource ceilings
//! (input bytes, output bytes, chunks, subchunks, bit operations, Huffman table
//! bounds, and backreference bounds), and excludes trailing DMA padding outside
//! the packed stream extent.
//!
//! Format specification provenance: public Rob Northen Compression (RNC)
//! method 1 container layout (18-byte big-endian header, reflected CRC-16
//! polynomial `0xA001`, LSB-first 16-bit bit buffer with interleaved literal
//! byte stream, canonical prefix Huffman tables for raw-run/distance/length).

use crate::headered_raw_deflate::RelativeByteRange;
use sha2::{Digest, Sha256};

const RNC_MAGIC: [u8; 3] = *b"RNC";
const RNC_METHOD_1: u8 = 0x01;
const RNC_HEADER_LEN: usize = 18;
const RNC_MAX_HUFF_SYMBOLS: usize = 16;
const RNC_MAX_HUFF_BITLEN: u8 = 15;
const RNC_CRC16_POLY: u16 = 0xa001;

/// Resource envelope checked before and during RNC method 1 decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rnc1Limits {
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub max_chunks: u8,
    pub max_subchunks: usize,
    pub max_bit_ops: usize,
}

impl Default for Rnc1Limits {
    fn default() -> Self {
        Self {
            max_input_bytes: 64 * 1024 * 1024,
            max_output_bytes: 64 * 1024 * 1024,
            max_chunks: u8::MAX,
            max_subchunks: 2_000_000,
            max_bit_ops: 16_000_000,
        }
    }
}

/// Trailing bytes after `18 + packed_len` (e.g. PI DMA alignment padding).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rnc1Suffix {
    pub offset: usize,
    pub len: usize,
    pub sha256: String,
}

/// Exact materialization result for one RNC method 1 stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rnc1DecodedStream {
    /// Header and packed payload `[cursor, cursor + 18 + packed_len)`.
    pub source_range: RelativeByteRange,
    /// Packed payload only `[cursor + 18, cursor + 18 + packed_len)`.
    pub packed_range: RelativeByteRange,
    /// Output range `[0, unpacked_len)`.
    pub output_range: RelativeByteRange,
    pub declared_output_len: usize,
    pub packed_crc: u16,
    pub unpacked_crc: u16,
    pub chunks: u8,
    pub source_sha256: String,
    pub output_sha256: String,
    pub bytes: Vec<u8>,
    pub trailing_suffix: Rnc1Suffix,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rnc1Error {
    InputLimitExceeded { bytes: usize, limit: usize },
    CursorOutsideSource { cursor: usize, source_len: usize },
    TruncatedHeader { cursor: usize },
    InvalidMagic { found: [u8; 3] },
    UnsupportedMethod { method: u8 },
    ZeroDeclaredOutput,
    ZeroDeclaredPacked,
    ZeroChunks,
    ChunkLimitExceeded { chunks: u8, limit: u8 },
    OutputLimitExceeded { bytes: usize, limit: usize },
    PackedExceedsSource { packed_len: usize, available: usize },
    PackedCrcMismatch { expected: u16, actual: u16 },
    EncryptedStreamUnsupported,
    MalformedHuffmanTable,
    InvalidHuffmanCode,
    BitOpLimitExceeded { limit: usize },
    SubchunkLimitExceeded { limit: usize },
    UnexpectedEof,
    BackreferenceOutOfRange { distance: usize, output_len: usize },
    OutputOverflow { declared: usize },
    OutputLengthMismatch { declared: usize, actual: usize },
    UnpackedCrcMismatch { expected: u16, actual: u16 },
    TrailingPackedBytes { unconsumed: usize },
}

/// Standard RNC reflected CRC-16 (polynomial `0xA001`, initial value `0x0000`).
pub fn rnc_crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in bytes {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ RNC_CRC16_POLY;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

#[derive(Clone, Copy, Debug)]
struct HuffEntry {
    bitlen: u8,
    mask: u16,
    reversed_code: u16,
    symbol: u8,
}

struct Rnc1BitReader<'a> {
    packed: &'a [u8],
    pos: usize,
    buf: u32,
    bits: u32,
    bit_ops: usize,
    max_bit_ops: usize,
}

impl<'a> Rnc1BitReader<'a> {
    fn new(packed: &'a [u8], max_bit_ops: usize) -> Self {
        Self {
            packed,
            pos: 0,
            buf: 0,
            bits: 0,
            bit_ops: 0,
            max_bit_ops,
        }
    }

    fn peek16(&self) -> u16 {
        let b0 = self.packed.get(self.pos).copied().unwrap_or(0);
        let b1 = self.packed.get(self.pos + 1).copied().unwrap_or(0);
        let next = u32::from(b0) | (u32::from(b1) << 8);
        ((self.buf | (next << self.bits)) & 0xffff) as u16
    }

    fn consume(&mut self, n: u32) -> Result<u32, Rnc1Error> {
        debug_assert!((1..=16).contains(&n));
        self.bit_ops = self.bit_ops.saturating_add(1);
        if self.bit_ops > self.max_bit_ops {
            return Err(Rnc1Error::BitOpLimitExceeded {
                limit: self.max_bit_ops,
            });
        }
        if self.bits < n {
            let remaining = self.packed.len().saturating_sub(self.pos);
            if remaining >= 2 {
                let lo = u32::from(self.packed[self.pos]);
                let hi = u32::from(self.packed[self.pos + 1]);
                self.buf |= (lo | (hi << 8)) << self.bits;
                self.pos += 2;
                self.bits += 16;
            } else if remaining == 1 {
                let lo = u32::from(self.packed[self.pos]);
                self.buf |= lo << self.bits;
                self.pos += 1;
                self.bits += 8;
            }
            if self.bits < n {
                return Err(Rnc1Error::UnexpectedEof);
            }
        }
        let mask = (1u32 << n) - 1;
        let value = self.buf & mask;
        self.buf >>= n;
        self.bits -= n;
        Ok(value)
    }

    fn read_huffman_table(&mut self) -> Result<Vec<HuffEntry>, Rnc1Error> {
        let count = self.consume(5)? as usize;
        if count > RNC_MAX_HUFF_SYMBOLS {
            return Err(Rnc1Error::MalformedHuffmanTable);
        }
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut lengths = [0u8; RNC_MAX_HUFF_SYMBOLS];
        for length in lengths.iter_mut().take(count) {
            *length = self.consume(4)? as u8;
        }
        let mut entries = Vec::with_capacity(count);
        let mut code = 0u32;
        let mut kraft = 0u32;
        for bitlen in 1..=RNC_MAX_HUFF_BITLEN {
            for (symbol, &length) in lengths.iter().take(count).enumerate() {
                if length == bitlen {
                    kraft = kraft
                        .checked_add(1u32 << (16 - u32::from(bitlen)))
                        .ok_or(Rnc1Error::MalformedHuffmanTable)?;
                    if kraft > (1u32 << 16) || code >= (1u32 << bitlen) {
                        return Err(Rnc1Error::MalformedHuffmanTable);
                    }
                    let mut reversed = 0u16;
                    for bit in 0..bitlen {
                        if (code >> bit) & 1 != 0 {
                            reversed |= 1u16 << (bitlen - 1 - bit);
                        }
                    }
                    entries.push(HuffEntry {
                        bitlen,
                        mask: (1u16 << bitlen) - 1,
                        reversed_code: reversed,
                        symbol: symbol as u8,
                    });
                    code += 1;
                }
            }
            code <<= 1;
        }
        Ok(entries)
    }

    fn decode_huffman_value(&mut self, table: &[HuffEntry]) -> Result<u32, Rnc1Error> {
        if table.is_empty() {
            return Err(Rnc1Error::MalformedHuffmanTable);
        }
        let window = self.peek16();
        let entry = table
            .iter()
            .copied()
            .find(|entry| (window & entry.mask) == entry.reversed_code)
            .ok_or(Rnc1Error::InvalidHuffmanCode)?;
        self.consume(u32::from(entry.bitlen))?;
        if entry.symbol >= 2 {
            let extra_bits = u32::from(entry.symbol - 1);
            let low = self.consume(extra_bits)?;
            Ok((1u32 << extra_bits) | low)
        } else {
            Ok(u32::from(entry.symbol))
        }
    }

    fn read_raw_bytes(&mut self, len: usize) -> Result<&'a [u8], Rnc1Error> {
        let end = self.pos.checked_add(len).ok_or(Rnc1Error::UnexpectedEof)?;
        let slice = self
            .packed
            .get(self.pos..end)
            .ok_or(Rnc1Error::UnexpectedEof)?;
        self.pos = end;
        Ok(slice)
    }

    fn bytes_read(&self) -> usize {
        self.pos
    }
}

/// Decode one bounded RNC method 1 stream beginning at `source_cursor`.
///
/// Trailing bytes after `source_cursor + 18 + packed_len` are excluded from
/// both CRC verification and bitstream consumption, and are summarized in
/// `trailing_suffix`.
pub fn materialize_rnc1_stream(
    source: &[u8],
    source_cursor: usize,
    limits: Rnc1Limits,
) -> Result<Rnc1DecodedStream, Rnc1Error> {
    if source.len() > limits.max_input_bytes {
        return Err(Rnc1Error::InputLimitExceeded {
            bytes: source.len(),
            limit: limits.max_input_bytes,
        });
    }
    if source_cursor > source.len() {
        return Err(Rnc1Error::CursorOutsideSource {
            cursor: source_cursor,
            source_len: source.len(),
        });
    }
    let header_end = source_cursor
        .checked_add(RNC_HEADER_LEN)
        .ok_or(Rnc1Error::TruncatedHeader {
            cursor: source_cursor,
        })?;
    let header = source
        .get(source_cursor..header_end)
        .ok_or(Rnc1Error::TruncatedHeader {
            cursor: source_cursor,
        })?;
    let magic = [header[0], header[1], header[2]];
    if magic != RNC_MAGIC {
        return Err(Rnc1Error::InvalidMagic { found: magic });
    }
    let method = header[3];
    if method != RNC_METHOD_1 {
        return Err(Rnc1Error::UnsupportedMethod { method });
    }
    let unpacked_len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
    let packed_len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let unpacked_crc = u16::from_be_bytes([header[12], header[13]]);
    let packed_crc = u16::from_be_bytes([header[14], header[15]]);
    let _leeway = header[16];
    let chunks = header[17];

    if unpacked_len == 0 {
        return Err(Rnc1Error::ZeroDeclaredOutput);
    }
    if packed_len == 0 {
        return Err(Rnc1Error::ZeroDeclaredPacked);
    }
    if chunks == 0 {
        return Err(Rnc1Error::ZeroChunks);
    }
    if chunks > limits.max_chunks {
        return Err(Rnc1Error::ChunkLimitExceeded {
            chunks,
            limit: limits.max_chunks,
        });
    }
    if unpacked_len > limits.max_output_bytes {
        return Err(Rnc1Error::OutputLimitExceeded {
            bytes: unpacked_len,
            limit: limits.max_output_bytes,
        });
    }
    let available = source.len() - header_end;
    let source_end = header_end.checked_add(packed_len).ok_or(
        Rnc1Error::PackedExceedsSource {
            packed_len,
            available,
        },
    )?;
    if source_end > source.len() {
        return Err(Rnc1Error::PackedExceedsSource {
            packed_len,
            available,
        });
    }

    let packed = &source[header_end..source_end];
    let actual_packed_crc = rnc_crc16(packed);
    if actual_packed_crc != packed_crc {
        return Err(Rnc1Error::PackedCrcMismatch {
            expected: packed_crc,
            actual: actual_packed_crc,
        });
    }

    let mut reader = Rnc1BitReader::new(packed, limits.max_bit_ops);
    let lock_and_pack_bits = reader.consume(2)?;
    if lock_and_pack_bits & 1 != 0 {
        return Err(Rnc1Error::EncryptedStreamUnsupported);
    }

    let mut output = Vec::with_capacity(unpacked_len);
    let mut total_subchunks = 0usize;
    for _ in 0..chunks {
        let raw_table = reader.read_huffman_table()?;
        let dist_table = reader.read_huffman_table()?;
        let len_table = reader.read_huffman_table()?;
        let subchunks = reader.consume(16)? as usize;
        if subchunks == 0 {
            return Err(Rnc1Error::MalformedHuffmanTable);
        }
        total_subchunks = total_subchunks.saturating_add(subchunks);
        if total_subchunks > limits.max_subchunks {
            return Err(Rnc1Error::SubchunkLimitExceeded {
                limit: limits.max_subchunks,
            });
        }
        for subchunk in 0..subchunks {
            let raw_len = reader.decode_huffman_value(&raw_table)? as usize;
            if raw_len > 0 {
                if output
                    .len()
                    .checked_add(raw_len)
                    .is_none_or(|end| end > unpacked_len)
                {
                    return Err(Rnc1Error::OutputOverflow {
                        declared: unpacked_len,
                    });
                }
                let raw = reader.read_raw_bytes(raw_len)?;
                output.extend_from_slice(raw);
            }
            if subchunk + 1 < subchunks {
                let distance = (reader.decode_huffman_value(&dist_table)? as usize)
                    .checked_add(1)
                    .ok_or(Rnc1Error::BackreferenceOutOfRange {
                        distance: usize::MAX,
                        output_len: output.len(),
                    })?;
                let match_len = (reader.decode_huffman_value(&len_table)? as usize)
                    .checked_add(2)
                    .ok_or(Rnc1Error::OutputOverflow {
                        declared: unpacked_len,
                    })?;
                if distance == 0 || distance > output.len() {
                    return Err(Rnc1Error::BackreferenceOutOfRange {
                        distance,
                        output_len: output.len(),
                    });
                }
                if output
                    .len()
                    .checked_add(match_len)
                    .is_none_or(|end| end > unpacked_len)
                {
                    return Err(Rnc1Error::OutputOverflow {
                        declared: unpacked_len,
                    });
                }
                for _ in 0..match_len {
                    let byte = output[output.len() - distance];
                    output.push(byte);
                }
            }
        }
    }

    if output.len() != unpacked_len {
        return Err(Rnc1Error::OutputLengthMismatch {
            declared: unpacked_len,
            actual: output.len(),
        });
    }
    let consumed = reader.bytes_read();
    if consumed != packed.len() {
        return Err(Rnc1Error::TrailingPackedBytes {
            unconsumed: packed.len().saturating_sub(consumed),
        });
    }
    let actual_unpacked_crc = rnc_crc16(&output);
    if actual_unpacked_crc != unpacked_crc {
        return Err(Rnc1Error::UnpackedCrcMismatch {
            expected: unpacked_crc,
            actual: actual_unpacked_crc,
        });
    }

    let source_range = RelativeByteRange {
        start: source_cursor,
        end: source_end,
    };
    let packed_range = RelativeByteRange {
        start: header_end,
        end: source_end,
    };
    let output_range = RelativeByteRange {
        start: 0,
        end: unpacked_len,
    };
    let trailing_suffix = Rnc1Suffix {
        offset: source_end,
        len: source.len() - source_end,
        sha256: sha256(&source[source_end..]),
    };
    Ok(Rnc1DecodedStream {
        source_range,
        packed_range,
        output_range,
        declared_output_len: unpacked_len,
        packed_crc,
        unpacked_crc,
        chunks,
        source_sha256: sha256(&source[source_range.start..source_range.end]),
        output_sha256: sha256(&output),
        bytes: output,
        trailing_suffix,
    })
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Token in a synthetic RNC method 1 stream (used for unit tests and bounded
/// guest-decoder equivalence probes).
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct Rnc1ChunkSpec<'a> {
    pub(crate) subchunks: Vec<(&'a [u8], Option<(u32, u32)>)>,
}

/// Encode a valid RNC method 1 stream from explicit literal/backreference
/// chunks. Every symbol uses a flat 4-bit canonical code over 16 symbols so
/// any valid RNC method 1 decoder decodes it deterministically.
#[cfg(test)]
pub(crate) fn encode_rnc1_stream(chunks: &[Rnc1ChunkSpec<'_>]) -> Vec<u8> {
    // Emit interleaved bit words (16-bit LE placeholders) and raw byte runs
    // in exact RNC method 1 order.
    struct Writer {
        out: Vec<u8>,
        word_pos: Option<usize>,
        buf: u32,
        bits: u32,
    }
    impl Writer {
        fn new() -> Self {
            Self {
                out: Vec::new(),
                word_pos: None,
                buf: 0,
                bits: 0,
            }
        }
        fn write_bits(&mut self, value: u32, count: u32) {
            for i in 0..count {
                if self.word_pos.is_none() {
                    self.word_pos = Some(self.out.len());
                    self.out.extend_from_slice(&[0, 0]);
                }
                let bit = (value >> i) & 1;
                self.buf |= bit << self.bits;
                self.bits += 1;
                if self.bits == 16 {
                    let pos = self.word_pos.take().unwrap_or(0);
                    self.out[pos] = (self.buf & 0xff) as u8;
                    self.out[pos + 1] = ((self.buf >> 8) & 0xff) as u8;
                    self.buf = 0;
                    self.bits = 0;
                }
            }
        }
        fn write_raw(&mut self, bytes: &[u8]) {
            self.out.extend_from_slice(bytes);
        }
        fn write_flat_table(&mut self) {
            // 16 symbols, each with bit length 4 (complete balanced tree).
            self.write_bits(16, 5);
            for _ in 0..16 {
                self.write_bits(4, 4);
            }
        }
        fn write_flat_value(&mut self, value: u32) {
            let (sym, extra_bits, extra_val) = if value < 2 {
                (value, 0, 0)
            } else {
                let msb = 31 - value.leading_zeros();
                (msb + 1, msb, value & ((1u32 << msb) - 1))
            };
            // Reverse 4-bit code `sym` for LSB-first stream.
            let mut rev = 0u32;
            for b in 0..4 {
                if (sym >> b) & 1 != 0 {
                    rev |= 1 << (3 - b);
                }
            }
            self.write_bits(rev, 4);
            if extra_bits > 0 {
                self.write_bits(extra_val, extra_bits);
            }
        }
        fn finish(mut self) -> Vec<u8> {
            if let Some(pos) = self.word_pos.take() {
                if self.bits == 0 {
                    // Unused trailing placeholder at end of buffer.
                    if pos + 2 == self.out.len() {
                        self.out.truncate(pos);
                    }
                } else if self.bits <= 8 && pos + 2 == self.out.len() {
                    self.out[pos] = (self.buf & 0xff) as u8;
                    self.out.pop();
                } else {
                    self.out[pos] = (self.buf & 0xff) as u8;
                    self.out[pos + 1] = ((self.buf >> 8) & 0xff) as u8;
                }
            }
            self.out
        }
    }

    let mut plain = Vec::new();
    let mut writer = Writer::new();
    writer.write_bits(0, 2); // lock=0, pack=0
    for chunk in chunks {
        writer.write_flat_table();
        writer.write_flat_table();
        writer.write_flat_table();
        writer.write_bits(chunk.subchunks.len() as u32, 16);
        for (idx, (raw, backref)) in chunk.subchunks.iter().enumerate() {
            writer.write_flat_value(raw.len() as u32);
            if !raw.is_empty() {
                writer.write_raw(raw);
                plain.extend_from_slice(raw);
            }
            if idx + 1 < chunk.subchunks.len() {
                if let Some((distance, length)) = *backref {
                    writer.write_flat_value(distance - 1);
                    writer.write_flat_value(length - 2);
                    for _ in 0..length {
                        let b = plain[plain.len() - distance as usize];
                        plain.push(b);
                    }
                }
            }
        }
    }
    let packed = writer.finish();
    let mut stream = Vec::with_capacity(RNC_HEADER_LEN + packed.len());
    stream.extend_from_slice(&RNC_MAGIC);
    stream.push(RNC_METHOD_1);
    stream.extend_from_slice(&(plain.len() as u32).to_be_bytes());
    stream.extend_from_slice(&(packed.len() as u32).to_be_bytes());
    stream.extend_from_slice(&rnc_crc16(&plain).to_be_bytes());
    stream.extend_from_slice(&rnc_crc16(&packed).to_be_bytes());
    stream.push(0); // leeway
    stream.push(chunks.len() as u8);
    stream.extend_from_slice(&packed);
    stream
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stream() -> (Vec<u8>, Vec<u8>) {
        // Two chunks: literals, non-overlapping backreference, and overlapping
        // RLE backreference (distance 2, length 6 -> repeats 2-byte pattern).
        let stream = encode_rnc1_stream(&[
            Rnc1ChunkSpec {
                subchunks: vec![
                    (b"ABCD1234", Some((4, 4))), // emits "1234"
                    (b"XY", Some((2, 6))),       // emits "XYXYXY"
                    (b"END", None),
                ],
            },
            Rnc1ChunkSpec {
                subchunks: vec![(b"chunk2-", Some((7, 7))), (b"!", None)],
            },
        ]);
        let expected = b"ABCD12341234XYXYXYXYENDchunk2-chunk2-!".to_vec();
        (stream, expected)
    }

    #[test]
    fn rnc1_decodes_valid_multichunk_stream_and_excludes_dma_padding() {
        let (stream, expected) = sample_stream();
        let mut padded = stream.clone();
        let dma_padding = [0xde, 0xad, 0xbe, 0xef, 0xaa, 0x55];
        padded.extend_from_slice(&dma_padding);

        let decoded = materialize_rnc1_stream(&padded, 0, Rnc1Limits::default()).unwrap();
        assert_eq!(decoded.bytes, expected);
        assert_eq!(decoded.declared_output_len, expected.len());
        assert_eq!(decoded.source_range.start, 0);
        assert_eq!(decoded.source_range.end, stream.len());
        assert_eq!(decoded.packed_range.start, RNC_HEADER_LEN);
        assert_eq!(decoded.packed_range.end, stream.len());
        assert_eq!(decoded.chunks, 2);
        assert_eq!(decoded.trailing_suffix.offset, stream.len());
        assert_eq!(decoded.trailing_suffix.len, dma_padding.len());
        assert_eq!(decoded.trailing_suffix.sha256, sha256(&dma_padding));
    }

    #[test]
    fn rnc1_rejects_unsupported_methods_and_bad_magic() {
        let (mut stream, _) = sample_stream();
        stream[3] = 0x02;
        assert_eq!(
            materialize_rnc1_stream(&stream, 0, Rnc1Limits::default()),
            Err(Rnc1Error::UnsupportedMethod { method: 0x02 })
        );
        stream[3] = 0x00;
        assert_eq!(
            materialize_rnc1_stream(&stream, 0, Rnc1Limits::default()),
            Err(Rnc1Error::UnsupportedMethod { method: 0x00 })
        );
        stream[0] = b'X';
        assert_eq!(
            materialize_rnc1_stream(&stream, 0, Rnc1Limits::default()),
            Err(Rnc1Error::InvalidMagic { found: *b"XNC" })
        );
    }

    #[test]
    fn rnc1_rejects_packed_and_unpacked_crc_mismatches() {
        let (mut bad_packed, _) = sample_stream();
        bad_packed[15] ^= 0x01;
        assert!(matches!(
            materialize_rnc1_stream(&bad_packed, 0, Rnc1Limits::default()),
            Err(Rnc1Error::PackedCrcMismatch { .. })
        ));

        let (mut bad_unpacked, _) = sample_stream();
        bad_unpacked[13] ^= 0x01;
        assert!(matches!(
            materialize_rnc1_stream(&bad_unpacked, 0, Rnc1Limits::default()),
            Err(Rnc1Error::UnpackedCrcMismatch { .. })
        ));
    }

    #[test]
    fn rnc1_rejects_malformed_huffman_table_lengths() {
        // Craft packed payload with lock=00, num=17 (>16) -> MalformedHuffmanTable.
        let packed = [0b0100_0100u8, 0x00, 0x00, 0x00];
        let mut stream = Vec::new();
        stream.extend_from_slice(&RNC_MAGIC);
        stream.push(RNC_METHOD_1);
        stream.extend_from_slice(&4u32.to_be_bytes());
        stream.extend_from_slice(&(packed.len() as u32).to_be_bytes());
        stream.extend_from_slice(&0u16.to_be_bytes());
        stream.extend_from_slice(&rnc_crc16(&packed).to_be_bytes());
        stream.push(0);
        stream.push(1);
        stream.extend_from_slice(&packed);
        assert_eq!(
            materialize_rnc1_stream(&stream, 0, Rnc1Limits::default()),
            Err(Rnc1Error::MalformedHuffmanTable)
        );

        // Over-subscribed canonical Huffman tree: 3 symbols all of length 1 (Kraft sum 3/2 > 1).
        // bits: lock=00 (2), count=3 (5: 00011), len0=1 (4: 0001), len1=1 (4: 0001), len2=1 (4: 0001)
        let mut bits_val = 0u32;
        bits_val |= 0 << 0; // 2 bits
        bits_val |= 3 << 2; // 5 bits (bits 2..7)
        bits_val |= 1 << 7; // 4 bits (bits 7..11)
        bits_val |= 1 << 11; // 4 bits (bits 11..15)
        bits_val |= 1 << 15; // 4 bits (bits 15..19)
        let packed_over = [
            (bits_val & 0xff) as u8,
            ((bits_val >> 8) & 0xff) as u8,
            ((bits_val >> 16) & 0xff) as u8,
            0,
        ];
        let mut over_stream = Vec::new();
        over_stream.extend_from_slice(&RNC_MAGIC);
        over_stream.push(RNC_METHOD_1);
        over_stream.extend_from_slice(&4u32.to_be_bytes());
        over_stream.extend_from_slice(&(packed_over.len() as u32).to_be_bytes());
        over_stream.extend_from_slice(&0u16.to_be_bytes());
        over_stream.extend_from_slice(&rnc_crc16(&packed_over).to_be_bytes());
        over_stream.push(0);
        over_stream.push(1);
        over_stream.extend_from_slice(&packed_over);
        assert_eq!(
            materialize_rnc1_stream(&over_stream, 0, Rnc1Limits::default()),
            Err(Rnc1Error::MalformedHuffmanTable)
        );
    }

    #[test]
    fn rnc1_rejects_backreference_past_start() {
        // Build a stream whose backreference distance exceeds current output length.
        // We craft it manually by encoding distance=10 after only 2 literal bytes.
        let mut stream = encode_rnc1_stream(&[Rnc1ChunkSpec {
            subchunks: vec![(b"AB", Some((1, 2))), (b"C", None)],
        }]);
        // Instead of guessing bit positions, build a direct minimal 1-chunk stream:
        // raw_table: 1 sym (sym 0, len 1 -> code 0) => raw_len = 0
        // dist_table: 1 sym (sym 0, len 1 -> code 0) => dist = 0 + 1 = 1 (past start when out is empty!)
        // len_table: 1 sym (sym 0, len 1 -> code 0) => len = 0 + 2 = 2
        // subchunks = 2
        let mut bits = 0u64;
        let mut pos = 0u32;
        let mut push = |val: u64, n: u32| {
            bits |= (val & ((1u64 << n) - 1)) << pos;
            pos += n;
        };
        push(0, 2); // lock=0, pack=0
        for _ in 0..3 {
            push(1, 5); // 1 symbol
            push(1, 4); // sym 0 has bitlen 1
        }
        push(2, 16); // 2 subchunks
        push(0, 1); // subchunk 0 raw_len = 0
        push(0, 1); // dist = 0 (+1 = 1, out.len() == 0 -> OOB!)
        push(0, 1); // len = 0 (+2 = 2)
        push(0, 1); // subchunk 1 raw_len = 0
        let nbytes = (pos as usize).div_ceil(8);
        let packed = bits.to_le_bytes()[..nbytes].to_vec();
        stream.clear();
        stream.extend_from_slice(&RNC_MAGIC);
        stream.push(RNC_METHOD_1);
        stream.extend_from_slice(&2u32.to_be_bytes());
        stream.extend_from_slice(&(packed.len() as u32).to_be_bytes());
        stream.extend_from_slice(&0u16.to_be_bytes());
        stream.extend_from_slice(&rnc_crc16(&packed).to_be_bytes());
        stream.push(0);
        stream.push(1);
        stream.extend_from_slice(&packed);

        assert_eq!(
            materialize_rnc1_stream(&stream, 0, Rnc1Limits::default()),
            Err(Rnc1Error::BackreferenceOutOfRange {
                distance: 1,
                output_len: 0,
            })
        );
    }

    #[test]
    fn rnc1_rejects_output_overflow_and_resource_limits() {
        let (mut overflow_stream, expected) = sample_stream();
        // Declare a smaller output length than the stream actually produces.
        overflow_stream[4..8].copy_from_slice(&((expected.len() - 4) as u32).to_be_bytes());
        assert_eq!(
            materialize_rnc1_stream(&overflow_stream, 0, Rnc1Limits::default()),
            Err(Rnc1Error::OutputOverflow {
                declared: expected.len() - 4,
            })
        );

        let (stream, expected) = sample_stream();
        assert_eq!(
            materialize_rnc1_stream(
                &stream,
                0,
                Rnc1Limits {
                    max_output_bytes: expected.len() - 1,
                    ..Default::default()
                }
            ),
            Err(Rnc1Error::OutputLimitExceeded {
                bytes: expected.len(),
                limit: expected.len() - 1,
            })
        );
        assert_eq!(
            materialize_rnc1_stream(
                &stream,
                0,
                Rnc1Limits {
                    max_chunks: 1,
                    ..Default::default()
                }
            ),
            Err(Rnc1Error::ChunkLimitExceeded {
                chunks: 2,
                limit: 1,
            })
        );
        assert_eq!(
            materialize_rnc1_stream(
                &stream,
                0,
                Rnc1Limits {
                    max_bit_ops: 5,
                    ..Default::default()
                }
            ),
            Err(Rnc1Error::BitOpLimitExceeded { limit: 5 })
        );
    }

    #[test]
    fn rnc1_rejects_encrypted_truncated_and_trailing_packed_bytes() {
        // 1. Encrypted stream (lock bit 0 set).
        let packed_enc = [0x01u8, 0x00, 0x00, 0x00];
        let mut enc_stream = Vec::new();
        enc_stream.extend_from_slice(&RNC_MAGIC);
        enc_stream.push(RNC_METHOD_1);
        enc_stream.extend_from_slice(&4u32.to_be_bytes());
        enc_stream.extend_from_slice(&(packed_enc.len() as u32).to_be_bytes());
        enc_stream.extend_from_slice(&0u16.to_be_bytes());
        enc_stream.extend_from_slice(&rnc_crc16(&packed_enc).to_be_bytes());
        enc_stream.push(0);
        enc_stream.push(1);
        enc_stream.extend_from_slice(&packed_enc);
        assert_eq!(
            materialize_rnc1_stream(&enc_stream, 0, Rnc1Limits::default()),
            Err(Rnc1Error::EncryptedStreamUnsupported)
        );

        // 2. Truncated DMA buffer (packed_len exceeds available source bytes).
        let (mut trunc, _) = sample_stream();
        let orig_len = trunc.len();
        trunc.truncate(orig_len - 2);
        assert!(matches!(
            materialize_rnc1_stream(&trunc, 0, Rnc1Limits::default()),
            Err(Rnc1Error::PackedExceedsSource { .. })
        ));

        // 3. Unconsumed trailing bytes inside declared `packed_len` (re-signed CRC).
        let (mut extra_packed, _) = sample_stream();
        extra_packed.extend_from_slice(&[0x00, 0x00]);
        let new_plen = (extra_packed.len() - RNC_HEADER_LEN) as u32;
        extra_packed[8..12].copy_from_slice(&new_plen.to_be_bytes());
        let new_pcrc = rnc_crc16(&extra_packed[RNC_HEADER_LEN..]);
        extra_packed[14..16].copy_from_slice(&new_pcrc.to_be_bytes());
        assert_eq!(
            materialize_rnc1_stream(&extra_packed, 0, Rnc1Limits::default()),
            Err(Rnc1Error::TrailingPackedBytes { unconsumed: 2 })
        );
    }
}
