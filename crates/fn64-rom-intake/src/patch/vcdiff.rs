//! Clean-room, dependency-free RFC 3284 VCDIFF decoder (with xdelta3
//! application-header and window Adler-32 checksum extensions).
//!
//! Provenance (public specifications only):
//! - RFC 3284 ("The VCDIFF Generic Differencing and Compression Data Format"),
//!   §§2–5, especially §5.6 (default code table) and §5.1–§5.3 (NEAR/SAME
//!   address cache).
//! - RFC 1950 §2.2 (Adler-32 checksum, modulus 65521, initial sums s1=1, s2=0).
//! - xdelta3 manual wire descriptions for optional header flag bit 2
//!   (`VCD_APPHEADER`, opaque length-prefixed application header) and window
//!   flag bit 2 (`VCD_ADLER32`, four-byte big-endian per-window Adler-32 over
//!   decoded target window bytes).
//!
//! Security & bounding invariants:
//! - Source slice <= 64 MiB ([`MAX_VCDIFF_SOURCE_BYTES`]), patch slice <= 65 MiB
//!   ([`MAX_VCDIFF_PATCH_BYTES`]), enforced even on direct slice entry.
//! - MSB-first base-128 integer decoder with checked multiply/add, <= 10 bytes,
//!   rejecting overlong (leading `0x80`), truncated, or overflowing encodings.
//! - Only header flags `0` or `4` are accepted; secondary compression, custom
//!   code tables, reserved bits, and non-zero versions fail with distinct typed
//!   reasons.
//! - Windows: `1..=4,096`, target window `1..=16 MiB`, dictionary segment
//!   `<= 64 MiB`, summed output `<= min(max_output_bytes, 64 MiB)`, executed
//!   operations `<= 16,777,216`.
//! - No input bytes are echoed in error messages.

use std::fmt;

use crate::patch::{PatchError, MAX_PATCH_BYTES};
#[cfg(test)]
use crate::MAX_ROM_BYTES;

pub const MAX_VCDIFF_SOURCE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_VCDIFF_PATCH_BYTES: usize = MAX_PATCH_BYTES;
pub const MAX_VCDIFF_APP_HEADER_BYTES: usize = 64 * 1024;
pub const MAX_VCDIFF_WINDOWS: usize = 4_096;
pub const MAX_VCDIFF_TARGET_WINDOW_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_VCDIFF_DICT_SEGMENT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_VCDIFF_EXECUTED_OPS: u64 = 16_777_216;

const VCDIFF_MAGIC_PREFIX: [u8; 3] = [0xD6, 0xC3, 0xC4];
const VCDIFF_VERSION_RFC3284: u8 = 0x00;

const HDR_DECOMPRESS: u8 = 1 << 0;
const HDR_CODETABLE: u8 = 1 << 1;
const HDR_APPHEADER: u8 = 1 << 2;
const HDR_KNOWN_MASK: u8 = HDR_DECOMPRESS | HDR_CODETABLE | HDR_APPHEADER;

const WIN_SOURCE: u8 = 1 << 0;
const WIN_TARGET: u8 = 1 << 1;
const WIN_ADLER32: u8 = 1 << 2;
const WIN_KNOWN_MASK: u8 = WIN_SOURCE | WIN_TARGET | WIN_ADLER32;

const DELTA_DATACOMP: u8 = 1 << 0;
const DELTA_INSTCOMP: u8 = 1 << 1;
const DELTA_ADDRCOMP: u8 = 1 << 2;
const DELTA_COMP_MASK: u8 = DELTA_DATACOMP | DELTA_INSTCOMP | DELTA_ADDRCOMP;

const NEAR_CACHE_SIZE: usize = 4;
const SAME_CACHE_BANKS: usize = 3;
const SAME_CACHE_SIZE: usize = SAME_CACHE_BANKS * 256;

/// Section of a VCDIFF stream where a decode or validation failure occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcdiffSection {
    SliceBounds,
    Header,
    AppHeader,
    WindowHeader,
    DeltaHeader,
    Data,
    Instructions,
    Addresses,
    Checksum,
    Output,
}

impl fmt::Display for VcdiffSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SliceBounds => "slice-bounds",
            Self::Header => "header",
            Self::AppHeader => "app-header",
            Self::WindowHeader => "window-header",
            Self::DeltaHeader => "delta-header",
            Self::Data => "data",
            Self::Instructions => "instructions",
            Self::Addresses => "addresses",
            Self::Checksum => "checksum",
            Self::Output => "output",
        })
    }
}

/// Typed VCDIFF failure reason (never embeds raw input bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcdiffReason {
    SourceExceedsLimit,
    PatchExceedsLimit,
    MissingMagic,
    UnsupportedVersion,
    SecondaryCompressionUnsupported,
    CustomCodeTableUnsupported,
    ReservedHeaderBits,
    AppHeaderExceedsLimit,
    TruncatedStream,
    InvalidIntegerOverlong,
    InvalidIntegerOverflow,
    TooFewWindows,
    TooManyWindows,
    ReservedWindowBits,
    MutuallyExclusiveWindowDictionary,
    DictionarySegmentExceedsLimit,
    DictionarySegmentOutOfBounds,
    TargetWindowEmpty,
    TargetWindowExceedsLimit,
    SummedOutputExceedsLimit,
    SectionCompressionUnsupported,
    ReservedDeltaBits,
    DeltaLengthMismatch,
    AllocationFailed,
    ZeroProgressInstruction,
    OperationLimitExceeded,
    CopyAddressOutOfBounds,
    CopyCrossesDictionaryBoundary,
    OutputWriteExceedsTargetWindow,
    UnusedDataBytes,
    UnusedAddressBytes,
    TargetWindowLengthMismatch,
    Adler32Mismatch,
}

impl fmt::Display for VcdiffReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SourceExceedsLimit => "source slice exceeds maximum size",
            Self::PatchExceedsLimit => "patch slice exceeds maximum size",
            Self::MissingMagic => "missing VCDIFF magic bytes",
            Self::UnsupportedVersion => "unsupported VCDIFF version byte",
            Self::SecondaryCompressionUnsupported => {
                "secondary compression is unsupported in clean-room VCDIFF"
            }
            Self::CustomCodeTableUnsupported => "custom VCDIFF code tables are unsupported",
            Self::ReservedHeaderBits => "reserved header indicator bits set",
            Self::AppHeaderExceedsLimit => "application header exceeds maximum size",
            Self::TruncatedStream => "unexpected end of VCDIFF stream",
            Self::InvalidIntegerOverlong => "overlong base-128 integer encoding",
            Self::InvalidIntegerOverflow => "base-128 integer overflow",
            Self::TooFewWindows => "VCDIFF stream contains zero windows",
            Self::TooManyWindows => "VCDIFF window count exceeds maximum",
            Self::ReservedWindowBits => "reserved window indicator bits set",
            Self::MutuallyExclusiveWindowDictionary => {
                "window sets both VCD_SOURCE and VCD_TARGET"
            }
            Self::DictionarySegmentExceedsLimit => "dictionary segment length exceeds maximum",
            Self::DictionarySegmentOutOfBounds => {
                "dictionary segment range exceeds available source or prior target bytes"
            }
            Self::TargetWindowEmpty => "target window length must be at least 1 byte",
            Self::TargetWindowExceedsLimit => "target window length exceeds maximum",
            Self::SummedOutputExceedsLimit => "cumulative output size exceeds limit",
            Self::SectionCompressionUnsupported => "delta section compression is unsupported",
            Self::ReservedDeltaBits => "reserved delta indicator bits set",
            Self::DeltaLengthMismatch => {
                "delta section lengths do not match declared delta encoding length"
            }
            Self::AllocationFailed => "failed to reserve output memory",
            Self::ZeroProgressInstruction => "instruction specifies zero-byte progress",
            Self::OperationLimitExceeded => "executed operation count exceeds maximum",
            Self::CopyAddressOutOfBounds => "COPY address is out of bounds",
            Self::CopyCrossesDictionaryBoundary => {
                "source COPY extends past the end of the dictionary segment"
            }
            Self::OutputWriteExceedsTargetWindow => {
                "instruction writes past declared target window length"
            }
            Self::UnusedDataBytes => "unused trailing bytes remain in data section",
            Self::UnusedAddressBytes => "unused trailing bytes remain in address section",
            Self::TargetWindowLengthMismatch => {
                "decoded window length does not match declared target window length"
            }
            Self::Adler32Mismatch => "window Adler-32 checksum mismatch",
        })
    }
}

/// Structured, byte-free diagnostic for a VCDIFF decoding error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VcdiffErrorDetail {
    pub reason: VcdiffReason,
    /// 1-based window ordinal (`None` for header or slice-entry failures).
    pub window: Option<usize>,
    pub section: VcdiffSection,
    /// Byte offset within the patch stream (or slice boundary).
    pub offset: usize,
    /// Failing limit when a cap or bound check failed.
    pub limit: Option<u64>,
}

impl fmt::Display for VcdiffErrorDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reason)?;
        if let Some(window) = self.window {
            write!(f, " (window {window}, section {}, offset {})", self.section, self.offset)?;
        } else {
            write!(f, " (section {}, offset {})", self.section, self.offset)?;
        }
        if let Some(limit) = self.limit {
            write!(f, " [limit {limit}]")?;
        }
        Ok(())
    }
}

fn vcdiff_err(
    reason: VcdiffReason,
    window: Option<usize>,
    section: VcdiffSection,
    offset: usize,
    limit: Option<u64>,
) -> PatchError {
    PatchError::Vcdiff(VcdiffErrorDetail {
        reason,
        window,
        section,
        offset,
        limit,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpKind {
    Noop,
    Run,
    Add,
    Copy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HalfInstruction {
    pub kind: OpKind,
    pub size: u8,
    pub mode: u8,
}

impl HalfInstruction {
    const NOOP: Self = Self {
        kind: OpKind::Noop,
        size: 0,
        mode: 0,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodeTableEntry {
    pub first: HalfInstruction,
    pub second: HalfInstruction,
}

/// Build the RFC 3284 §5.6 default 256-entry VCDIFF code table.
pub(crate) const fn build_default_code_table() -> [CodeTableEntry; 256] {
    let mut table = [CodeTableEntry {
        first: HalfInstruction::NOOP,
        second: HalfInstruction::NOOP,
    }; 256];

    // 0: RUN size=0
    table[0] = CodeTableEntry {
        first: HalfInstruction {
            kind: OpKind::Run,
            size: 0,
            mode: 0,
        },
        second: HalfInstruction::NOOP,
    };

    // 1..=18: ADD size=0 (idx 1), then ADD size=1..=17 (idx 2..=18)
    let mut idx = 1usize;
    while idx <= 18 {
        table[idx] = CodeTableEntry {
            first: HalfInstruction {
                kind: OpKind::Add,
                size: (idx - 1) as u8,
                mode: 0,
            },
            second: HalfInstruction::NOOP,
        };
        idx += 1;
    }

    // 19..=162: COPY for modes 0..=8; per mode: size=0 then size=4..=18 (16 entries each)
    let mut mode = 0u8;
    while mode < 9 {
        table[idx] = CodeTableEntry {
            first: HalfInstruction {
                kind: OpKind::Copy,
                size: 0,
                mode,
            },
            second: HalfInstruction::NOOP,
        };
        idx += 1;
        let mut size = 4u8;
        while size <= 18 {
            table[idx] = CodeTableEntry {
                first: HalfInstruction {
                    kind: OpKind::Copy,
                    size,
                    mode,
                },
                second: HalfInstruction::NOOP,
            };
            idx += 1;
            size += 1;
        }
        mode += 1;
    }

    // 163..=234: ADD(1..=4) + COPY(4..=6) for modes 0..=5
    mode = 0;
    while mode < 6 {
        let mut add_size = 1u8;
        while add_size <= 4 {
            let mut copy_size = 4u8;
            while copy_size <= 6 {
                table[idx] = CodeTableEntry {
                    first: HalfInstruction {
                        kind: OpKind::Add,
                        size: add_size,
                        mode: 0,
                    },
                    second: HalfInstruction {
                        kind: OpKind::Copy,
                        size: copy_size,
                        mode,
                    },
                };
                idx += 1;
                copy_size += 1;
            }
            add_size += 1;
        }
        mode += 1;
    }

    // 235..=246: ADD(1..=4) + COPY(4) for modes 6..=8
    mode = 6;
    while mode < 9 {
        let mut add_size = 1u8;
        while add_size <= 4 {
            table[idx] = CodeTableEntry {
                first: HalfInstruction {
                    kind: OpKind::Add,
                    size: add_size,
                    mode: 0,
                },
                second: HalfInstruction {
                    kind: OpKind::Copy,
                    size: 4,
                    mode,
                },
            };
            idx += 1;
            add_size += 1;
        }
        mode += 1;
    }

    // 247..=255: COPY(4, mode) + ADD(1) for modes 0..=8
    mode = 0;
    while mode < 9 {
        table[idx] = CodeTableEntry {
            first: HalfInstruction {
                kind: OpKind::Copy,
                size: 4,
                mode,
            },
            second: HalfInstruction {
                kind: OpKind::Add,
                size: 1,
                mode: 0,
            },
        };
        idx += 1;
        mode += 1;
    }

    assert!(idx == 256);
    table
}

pub(crate) const DEFAULT_CODE_TABLE: [CodeTableEntry; 256] = build_default_code_table();

/// RFC 1950 §2.2 Adler-32 checksum (s1 = 1, s2 = 0, modulus 65521).
pub(crate) fn adler32(bytes: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    // Defer modulo up to NMAX=5552 bytes (largest chunk before u32 overflow).
    const NMAX: usize = 5_552;
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for chunk in bytes.chunks(NMAX) {
        for &b in chunk {
            s1 += u32::from(b);
            s2 += s1;
        }
        s1 %= MOD_ADLER;
        s2 %= MOD_ADLER;
    }
    (s2 << 16) | s1
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// Absolute offset of `bytes[0]` inside the outer patch slice.
    base_offset: usize,
    section: VcdiffSection,
    window: Option<usize>,
}

impl<'a> Cursor<'a> {
    fn new(
        bytes: &'a [u8],
        base_offset: usize,
        section: VcdiffSection,
        window: Option<usize>,
    ) -> Self {
        Self {
            bytes,
            pos: 0,
            base_offset,
            section,
            window,
        }
    }

    fn abs_offset(&self) -> usize {
        self.base_offset + self.pos
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    fn is_empty(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn read_u8(&mut self) -> Result<u8, PatchError> {
        let Some(&b) = self.bytes.get(self.pos) else {
            return Err(vcdiff_err(
                VcdiffReason::TruncatedStream,
                self.window,
                self.section,
                self.abs_offset(),
                None,
            ));
        };
        self.pos += 1;
        Ok(b)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], PatchError> {
        let start = self.pos;
        let Some(end) = start.checked_add(len).filter(|&end| end <= self.bytes.len()) else {
            return Err(vcdiff_err(
                VcdiffReason::TruncatedStream,
                self.window,
                self.section,
                self.abs_offset(),
                None,
            ));
        };
        self.pos = end;
        Ok(&self.bytes[start..end])
    }

    /// Decode an RFC 3284 §2 MSB-first base-128 integer into `u64`.
    /// Rejects truncated, overlong (leading `0x80`), >10-byte, and overflowing
    /// encodings.
    fn read_varint_u64(&mut self) -> Result<u64, PatchError> {
        let start_offset = self.abs_offset();
        let mut value: u64 = 0;
        for byte_idx in 0..10 {
            let b = self.read_u8()?;
            if byte_idx == 0 && b == 0x80 {
                return Err(vcdiff_err(
                    VcdiffReason::InvalidIntegerOverlong,
                    self.window,
                    self.section,
                    start_offset,
                    None,
                ));
            }
            let payload = u64::from(b & 0x7F);
            value = value
                .checked_mul(128)
                .and_then(|v| v.checked_add(payload))
                .ok_or_else(|| {
                    vcdiff_err(
                        VcdiffReason::InvalidIntegerOverflow,
                        self.window,
                        self.section,
                        start_offset,
                        Some(u64::MAX),
                    )
                })?;
            if (b & 0x80) == 0 {
                return Ok(value);
            }
        }
        Err(vcdiff_err(
            VcdiffReason::InvalidIntegerOverflow,
            self.window,
            self.section,
            start_offset,
            Some(10),
        ))
    }

    fn read_varint_usize(&mut self) -> Result<usize, PatchError> {
        let start_offset = self.abs_offset();
        let val = self.read_varint_u64()?;
        usize::try_from(val).map_err(|_| {
            vcdiff_err(
                VcdiffReason::InvalidIntegerOverflow,
                self.window,
                self.section,
                start_offset,
                Some(usize::MAX as u64),
            )
        })
    }
}

struct AddressCache {
    near: [usize; NEAR_CACHE_SIZE],
    next_slot: usize,
    same: [usize; SAME_CACHE_SIZE],
}

impl AddressCache {
    fn new() -> Self {
        Self {
            near: [0; NEAR_CACHE_SIZE],
            next_slot: 0,
            same: [0; SAME_CACHE_SIZE],
        }
    }

    fn update(&mut self, addr: usize) {
        self.near[self.next_slot] = addr;
        self.next_slot = (self.next_slot + 1) % NEAR_CACHE_SIZE;
        self.same[addr % SAME_CACHE_SIZE] = addr;
    }

    fn decode(
        &mut self,
        mode: u8,
        here: usize,
        addr_cursor: &mut Cursor<'_>,
    ) -> Result<usize, PatchError> {
        let start_offset = addr_cursor.abs_offset();
        let addr = match mode {
            // VCD_SELF
            0 => addr_cursor.read_varint_usize()?,
            // VCD_HERE
            1 => {
                let d = addr_cursor.read_varint_usize()?;
                here.checked_sub(d).ok_or_else(|| {
                    vcdiff_err(
                        VcdiffReason::CopyAddressOutOfBounds,
                        addr_cursor.window,
                        VcdiffSection::Addresses,
                        start_offset,
                        Some(here as u64),
                    )
                })?
            }
            // NEAR slots 0..3 (modes 2..=5)
            2..=5 => {
                let slot = usize::from(mode - 2);
                let d = addr_cursor.read_varint_usize()?;
                self.near[slot].checked_add(d).ok_or_else(|| {
                    vcdiff_err(
                        VcdiffReason::CopyAddressOutOfBounds,
                        addr_cursor.window,
                        VcdiffSection::Addresses,
                        start_offset,
                        Some(here as u64),
                    )
                })?
            }
            // SAME banks 0..2 (modes 6..=8)
            6..=8 => {
                let bank = usize::from(mode - 6);
                let b = usize::from(addr_cursor.read_u8()?);
                self.same[bank * 256 + b]
            }
            _ => unreachable!("default table only uses address modes 0..=8"),
        };

        if addr >= here {
            return Err(vcdiff_err(
                VcdiffReason::CopyAddressOutOfBounds,
                addr_cursor.window,
                VcdiffSection::Addresses,
                start_offset,
                Some(here as u64),
            ));
        }

        self.update(addr);
        Ok(addr)
    }
}

#[derive(Clone, Copy)]
enum DictSource {
    Empty,
    Source { start: usize, len: usize },
    PriorTarget { start: usize, len: usize },
}

impl DictSource {
    fn len(self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Source { len, .. } | Self::PriorTarget { len, .. } => len,
        }
    }
}

/// Apply an RFC 3284 VCDIFF patch (plus xdelta3 application header and
/// per-window Adler-32 extensions) to `source`, strictly enforcing all size,
/// window, operation, and checksum limits without exposing raw input bytes.
pub fn apply_vcdiff(
    source: &[u8],
    patch: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<u8>, PatchError> {
    if source.len() > MAX_VCDIFF_SOURCE_BYTES {
        return Err(vcdiff_err(
            VcdiffReason::SourceExceedsLimit,
            None,
            VcdiffSection::SliceBounds,
            0,
            Some(MAX_VCDIFF_SOURCE_BYTES as u64),
        ));
    }
    if patch.len() > MAX_VCDIFF_PATCH_BYTES {
        return Err(vcdiff_err(
            VcdiffReason::PatchExceedsLimit,
            None,
            VcdiffSection::SliceBounds,
            0,
            Some(MAX_VCDIFF_PATCH_BYTES as u64),
        ));
    }

    let output_cap = max_output_bytes.min(MAX_VCDIFF_SOURCE_BYTES);

    let mut outer = Cursor::new(patch, 0, VcdiffSection::Header, None);
    let magic_prefix = outer.read_slice(3)?;
    if magic_prefix != VCDIFF_MAGIC_PREFIX {
        return Err(vcdiff_err(
            VcdiffReason::MissingMagic,
            None,
            VcdiffSection::Header,
            0,
            None,
        ));
    }
    let version = outer.read_u8()?;
    if version != VCDIFF_VERSION_RFC3284 {
        return Err(vcdiff_err(
            VcdiffReason::UnsupportedVersion,
            None,
            VcdiffSection::Header,
            3,
            Some(u64::from(VCDIFF_VERSION_RFC3284)),
        ));
    }

    let hdr_indicator = outer.read_u8()?;
    if (hdr_indicator & HDR_DECOMPRESS) != 0 {
        return Err(vcdiff_err(
            VcdiffReason::SecondaryCompressionUnsupported,
            None,
            VcdiffSection::Header,
            4,
            None,
        ));
    }
    if (hdr_indicator & HDR_CODETABLE) != 0 {
        return Err(vcdiff_err(
            VcdiffReason::CustomCodeTableUnsupported,
            None,
            VcdiffSection::Header,
            4,
            None,
        ));
    }
    if (hdr_indicator & !HDR_KNOWN_MASK) != 0 {
        return Err(vcdiff_err(
            VcdiffReason::ReservedHeaderBits,
            None,
            VcdiffSection::Header,
            4,
            None,
        ));
    }

    if (hdr_indicator & HDR_APPHEADER) != 0 {
        outer.section = VcdiffSection::AppHeader;
        let len_offset = outer.abs_offset();
        let app_hdr_len = outer.read_varint_usize()?;
        if app_hdr_len > MAX_VCDIFF_APP_HEADER_BYTES {
            return Err(vcdiff_err(
                VcdiffReason::AppHeaderExceedsLimit,
                None,
                VcdiffSection::AppHeader,
                len_offset,
                Some(MAX_VCDIFF_APP_HEADER_BYTES as u64),
            ));
        }
        // Skip opaque application header bytes; never interpret filenames.
        let _ = outer.read_slice(app_hdr_len)?;
    }

    if outer.is_empty() {
        return Err(vcdiff_err(
            VcdiffReason::TooFewWindows,
            None,
            VcdiffSection::WindowHeader,
            outer.abs_offset(),
            Some(1),
        ));
    }

    let mut output: Vec<u8> = Vec::new();
    let mut window_count: usize = 0;
    let mut executed_ops: u64 = 0;

    while !outer.is_empty() {
        window_count += 1;
        if window_count > MAX_VCDIFF_WINDOWS {
            return Err(vcdiff_err(
                VcdiffReason::TooManyWindows,
                Some(window_count),
                VcdiffSection::WindowHeader,
                outer.abs_offset(),
                Some(MAX_VCDIFF_WINDOWS as u64),
            ));
        }

        outer.window = Some(window_count);
        outer.section = VcdiffSection::WindowHeader;
        let win_ind_offset = outer.abs_offset();
        let win_indicator = outer.read_u8()?;

        if (win_indicator & !WIN_KNOWN_MASK) != 0 {
            return Err(vcdiff_err(
                VcdiffReason::ReservedWindowBits,
                Some(window_count),
                VcdiffSection::WindowHeader,
                win_ind_offset,
                None,
            ));
        }
        let use_source = (win_indicator & WIN_SOURCE) != 0;
        let use_target = (win_indicator & WIN_TARGET) != 0;
        let has_adler32 = (win_indicator & WIN_ADLER32) != 0;

        if use_source && use_target {
            return Err(vcdiff_err(
                VcdiffReason::MutuallyExclusiveWindowDictionary,
                Some(window_count),
                VcdiffSection::WindowHeader,
                win_ind_offset,
                None,
            ));
        }

        let window_start = output.len();
        let dict = if use_source || use_target {
            let seg_len_offset = outer.abs_offset();
            let seg_len = outer.read_varint_usize()?;
            if seg_len > MAX_VCDIFF_DICT_SEGMENT_BYTES {
                return Err(vcdiff_err(
                    VcdiffReason::DictionarySegmentExceedsLimit,
                    Some(window_count),
                    VcdiffSection::WindowHeader,
                    seg_len_offset,
                    Some(MAX_VCDIFF_DICT_SEGMENT_BYTES as u64),
                ));
            }
            let seg_pos_offset = outer.abs_offset();
            let seg_pos = outer.read_varint_usize()?;
            let avail = if use_source { source.len() } else { window_start };
            let end = seg_pos.checked_add(seg_len);
            if end.is_none_or(|e| e > avail) {
                return Err(vcdiff_err(
                    VcdiffReason::DictionarySegmentOutOfBounds,
                    Some(window_count),
                    VcdiffSection::WindowHeader,
                    seg_pos_offset,
                    Some(avail as u64),
                ));
            }
            if use_source {
                DictSource::Source {
                    start: seg_pos,
                    len: seg_len,
                }
            } else {
                DictSource::PriorTarget {
                    start: seg_pos,
                    len: seg_len,
                }
            }
        } else {
            DictSource::Empty
        };

        let delta_len = outer.read_varint_usize()?;
        let delta_base_offset = outer.abs_offset();
        let delta_slice = outer.read_slice(delta_len)?;

        let mut delta = Cursor::new(
            delta_slice,
            delta_base_offset,
            VcdiffSection::DeltaHeader,
            Some(window_count),
        );

        let target_len_offset = delta.abs_offset();
        let target_window_len = delta.read_varint_usize()?;
        if target_window_len == 0 {
            return Err(vcdiff_err(
                VcdiffReason::TargetWindowEmpty,
                Some(window_count),
                VcdiffSection::DeltaHeader,
                target_len_offset,
                Some(1),
            ));
        }
        if target_window_len > MAX_VCDIFF_TARGET_WINDOW_BYTES {
            return Err(vcdiff_err(
                VcdiffReason::TargetWindowExceedsLimit,
                Some(window_count),
                VcdiffSection::DeltaHeader,
                target_len_offset,
                Some(MAX_VCDIFF_TARGET_WINDOW_BYTES as u64),
            ));
        }
        let next_total_output = window_start
            .checked_add(target_window_len)
            .filter(|&total| total <= output_cap)
            .ok_or_else(|| {
                vcdiff_err(
                    VcdiffReason::SummedOutputExceedsLimit,
                    Some(window_count),
                    VcdiffSection::DeltaHeader,
                    target_len_offset,
                    Some(output_cap as u64),
                )
            })?;

        let delta_ind_offset = delta.abs_offset();
        let delta_indicator = delta.read_u8()?;
        if (delta_indicator & DELTA_COMP_MASK) != 0 {
            return Err(vcdiff_err(
                VcdiffReason::SectionCompressionUnsupported,
                Some(window_count),
                VcdiffSection::DeltaHeader,
                delta_ind_offset,
                None,
            ));
        }
        if delta_indicator != 0 {
            return Err(vcdiff_err(
                VcdiffReason::ReservedDeltaBits,
                Some(window_count),
                VcdiffSection::DeltaHeader,
                delta_ind_offset,
                None,
            ));
        }

        let data_len = delta.read_varint_usize()?;
        let inst_len = delta.read_varint_usize()?;
        let addr_len = delta.read_varint_usize()?;

        let expected_adler32 = if has_adler32 {
            let checksum_bytes = delta.read_slice(4)?;
            Some(u32::from_be_bytes([
                checksum_bytes[0],
                checksum_bytes[1],
                checksum_bytes[2],
                checksum_bytes[3],
            ]))
        } else {
            None
        };

        let sections_sum = data_len
            .checked_add(inst_len)
            .and_then(|s| s.checked_add(addr_len));
        if sections_sum != Some(delta.remaining()) {
            return Err(vcdiff_err(
                VcdiffReason::DeltaLengthMismatch,
                Some(window_count),
                VcdiffSection::DeltaHeader,
                delta.abs_offset(),
                Some(delta.remaining() as u64),
            ));
        }

        let data_base = delta.abs_offset();
        let data_slice = delta.read_slice(data_len)?;
        let inst_base = delta.abs_offset();
        let inst_slice = delta.read_slice(inst_len)?;
        let addr_base = delta.abs_offset();
        let addr_slice = delta.read_slice(addr_len)?;

        // Fallible reservation after header/length validation succeeds.
        output.try_reserve(target_window_len).map_err(|_| {
            vcdiff_err(
                VcdiffReason::AllocationFailed,
                Some(window_count),
                VcdiffSection::Output,
                delta_base_offset,
                Some(next_total_output as u64),
            )
        })?;

        let mut data_cur = Cursor::new(data_slice, data_base, VcdiffSection::Data, Some(window_count));
        let mut inst_cur = Cursor::new(
            inst_slice,
            inst_base,
            VcdiffSection::Instructions,
            Some(window_count),
        );
        let mut addr_cur = Cursor::new(
            addr_slice,
            addr_base,
            VcdiffSection::Addresses,
            Some(window_count),
        );
        let mut cache = AddressCache::new();
        let dict_len = dict.len();

        while !inst_cur.is_empty() {
            let op_offset = inst_cur.abs_offset();
            let opcode = inst_cur.read_u8()?;
            let entry = DEFAULT_CODE_TABLE[usize::from(opcode)];

            for half in [entry.first, entry.second] {
                if half.kind == OpKind::Noop {
                    continue;
                }
                executed_ops += 1;
                if executed_ops > MAX_VCDIFF_EXECUTED_OPS {
                    return Err(vcdiff_err(
                        VcdiffReason::OperationLimitExceeded,
                        Some(window_count),
                        VcdiffSection::Instructions,
                        op_offset,
                        Some(MAX_VCDIFF_EXECUTED_OPS),
                    ));
                }

                let size = if half.size == 0 {
                    let sz_offset = inst_cur.abs_offset();
                    let sz = inst_cur.read_varint_usize()?;
                    if sz == 0 {
                        return Err(vcdiff_err(
                            VcdiffReason::ZeroProgressInstruction,
                            Some(window_count),
                            VcdiffSection::Instructions,
                            sz_offset,
                            Some(1),
                        ));
                    }
                    sz
                } else {
                    usize::from(half.size)
                };

                let produced = output.len() - window_start;
                if produced
                    .checked_add(size)
                    .is_none_or(|end| end > target_window_len)
                {
                    return Err(vcdiff_err(
                        VcdiffReason::OutputWriteExceedsTargetWindow,
                        Some(window_count),
                        VcdiffSection::Output,
                        op_offset,
                        Some(target_window_len as u64),
                    ));
                }

                match half.kind {
                    OpKind::Noop => unreachable!(),
                    OpKind::Run => {
                        let byte = data_cur.read_u8()?;
                        output.resize(output.len() + size, byte);
                    }
                    OpKind::Add => {
                        let literal = data_cur.read_slice(size)?;
                        output.extend_from_slice(literal);
                    }
                    OpKind::Copy => {
                        let here = dict_len.checked_add(produced).ok_or_else(|| {
                            vcdiff_err(
                                VcdiffReason::CopyAddressOutOfBounds,
                                Some(window_count),
                                VcdiffSection::Addresses,
                                addr_cur.abs_offset(),
                                Some(usize::MAX as u64),
                            )
                        })?;
                        let addr_offset = addr_cur.abs_offset();
                        let addr = cache.decode(half.mode, here, &mut addr_cur)?;

                        if addr < dict_len {
                            let copy_end = addr.checked_add(size);
                            if copy_end.is_none_or(|end| end > dict_len) {
                                return Err(vcdiff_err(
                                    VcdiffReason::CopyCrossesDictionaryBoundary,
                                    Some(window_count),
                                    VcdiffSection::Addresses,
                                    addr_offset,
                                    Some(dict_len as u64),
                                ));
                            }
                            match dict {
                                DictSource::Empty => unreachable!("addr < 0 is impossible"),
                                DictSource::Source { start, .. } => {
                                    let s = start + addr;
                                    output.extend_from_slice(&source[s..s + size]);
                                }
                                DictSource::PriorTarget { start, .. } => {
                                    // Non-overlapping slice in output[..window_start],
                                    // copied directly without cloning the whole prefix.
                                    let s = start + addr;
                                    output.extend_from_within(s..s + size);
                                }
                            }
                        } else {
                            // Forward bytewise expansion inside current target window,
                            // supporting self-overlapping copies (RFC 3284 §3).
                            let rel = addr - dict_len;
                            let mut read_idx = window_start + rel;
                            for _ in 0..size {
                                let b = output[read_idx];
                                output.push(b);
                                read_idx += 1;
                            }
                        }
                    }
                }
            }
        }

        if !data_cur.is_empty() {
            return Err(vcdiff_err(
                VcdiffReason::UnusedDataBytes,
                Some(window_count),
                VcdiffSection::Data,
                data_cur.abs_offset(),
                Some(0),
            ));
        }
        if !addr_cur.is_empty() {
            return Err(vcdiff_err(
                VcdiffReason::UnusedAddressBytes,
                Some(window_count),
                VcdiffSection::Addresses,
                addr_cur.abs_offset(),
                Some(0),
            ));
        }

        let produced = output.len() - window_start;
        if produced != target_window_len {
            return Err(vcdiff_err(
                VcdiffReason::TargetWindowLengthMismatch,
                Some(window_count),
                VcdiffSection::Output,
                delta_base_offset,
                Some(target_window_len as u64),
            ));
        }

        if let Some(expected) = expected_adler32 {
            let actual = adler32(&output[window_start..]);
            if actual != expected {
                return Err(vcdiff_err(
                    VcdiffReason::Adler32Mismatch,
                    Some(window_count),
                    VcdiffSection::Checksum,
                    delta_base_offset,
                    None,
                ));
            }
        }
    }

    Ok(output)
}

#[cfg(test)]
mod tests;
