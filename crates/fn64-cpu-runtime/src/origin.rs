//! Provenance and validated address-span types for native code execution.
//!
//! [`CodeOrigin`] distinguishes proven discovery-backed native code from
//! guarded runtime-verified native code so counters, receipts, and gates can
//! never conflate them. [`DirectMappedSpan`] and [`TlbMappedSpan`] enforce
//! virtual-to-physical segment invariants at type-construction boundaries so a
//! direct-mapped overlay or capture runner cannot compile with an unvalidated
//! KUSEG/KSEG2 span.

use std::ops::Range;

use crate::{BackedExecutableSpanV1, GuestPc, RDRAM_LEN};

/// What justified compiling a run of native code.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum CodeOrigin {
    /// Resident bank code proven from the cartridge boot copy.
    ProvenResident = 0,
    /// Overlay code proven from a recovered cartridge descriptor or DMA table.
    ProvenOverlay = 1,
    /// Unproven code inside the resident bank's gaps or called-function closure;
    /// each turn is verified against live memory before running.
    ResidentGap = 2,
    /// Code captured from a deterministic boot-corridor run; each turn is
    /// verified against live memory before running.
    BootCapture = 3,
    /// Code observed during play and compiled as a guarded image.
    PlayObserved = 4,
}

impl CodeOrigin {
    pub const COUNT: usize = 5;

    pub const ALL: [Self; Self::COUNT] = [
        Self::ProvenResident,
        Self::ProvenOverlay,
        Self::ResidentGap,
        Self::BootCapture,
        Self::PlayObserved,
    ];

    /// Whether static discovery proved this code from the cartridge. Everything
    /// else executes only because a live-memory guard admitted the turn.
    pub const fn is_proven(self) -> bool {
        matches!(self, Self::ProvenResident | Self::ProvenOverlay)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProvenResident => "proven_resident",
            Self::ProvenOverlay => "proven_overlay",
            Self::ResidentGap => "resident_gap",
            Self::BootCapture => "boot_capture",
            Self::PlayObserved => "play_observed",
        }
    }

    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Per-origin native execution and lifecycle counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OriginCounts {
    pub instructions: u64,
    pub entries: u64,
    pub activations: u64,
    pub retirements: u64,
}

/// Exhaustive per-origin native counters, keyed by [`CodeOrigin`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeOriginCounts {
    pub proven_resident: OriginCounts,
    pub proven_overlay: OriginCounts,
    pub resident_gap: OriginCounts,
    pub boot_capture: OriginCounts,
    pub play_observed: OriginCounts,
}

impl NativeOriginCounts {
    pub const fn get(&self, origin: CodeOrigin) -> &OriginCounts {
        match origin {
            CodeOrigin::ProvenResident => &self.proven_resident,
            CodeOrigin::ProvenOverlay => &self.proven_overlay,
            CodeOrigin::ResidentGap => &self.resident_gap,
            CodeOrigin::BootCapture => &self.boot_capture,
            CodeOrigin::PlayObserved => &self.play_observed,
        }
    }

    pub fn get_mut(&mut self, origin: CodeOrigin) -> &mut OriginCounts {
        match origin {
            CodeOrigin::ProvenResident => &mut self.proven_resident,
            CodeOrigin::ProvenOverlay => &mut self.proven_overlay,
            CodeOrigin::ResidentGap => &mut self.resident_gap,
            CodeOrigin::BootCapture => &mut self.boot_capture,
            CodeOrigin::PlayObserved => &mut self.play_observed,
        }
    }
}

/// Native execution work at runner return, partitioned by [`CodeOrigin`].
/// A turn that exits with `BlockExit::ImageChanged` counts its retired prefix
/// under the image's origin as well as `image_changed_exits`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeCounts {
    pub by_origin: NativeOriginCounts,
    pub image_changed_exits: u64,
    pub staged_images: u64,
    /// Distinct precompiled generations activated at least once during the run.
    pub adopted_images: u64,
}

impl NativeCounts {
    pub const fn origin(&self, origin: CodeOrigin) -> &OriginCounts {
        self.by_origin.get(origin)
    }

    pub fn origin_mut(&mut self, origin: CodeOrigin) -> &mut OriginCounts {
        self.by_origin.get_mut(origin)
    }

    pub fn total_instructions(&self) -> u64 {
        CodeOrigin::ALL
            .into_iter()
            .map(|origin| self.origin(origin).instructions)
            .sum()
    }

    pub fn proven_instructions(&self) -> u64 {
        CodeOrigin::ALL
            .into_iter()
            .filter(|origin| origin.is_proven())
            .map(|origin| self.origin(origin).instructions)
            .sum()
    }

    pub fn guarded_instructions(&self) -> u64 {
        CodeOrigin::ALL
            .into_iter()
            .filter(|origin| !origin.is_proven())
            .map(|origin| self.origin(origin).instructions)
            .sum()
    }
}

const KSEG0_START: u32 = 0x8000_0000;
const KSEG0_RDRAM_END: u32 = KSEG0_START + RDRAM_LEN as u32;
const KSEG1_START: u32 = 0xa000_0000;
const KSEG2_START: u32 = 0xc000_0000;

/// Why a virtual range cannot be represented as a [`DirectMappedSpan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DirectMappedSpanError {
    #[error("direct-mapped span length must be nonzero and word-aligned, got {byte_len} bytes")]
    InvalidLength { byte_len: u32 },
    #[error("direct-mapped span start {va_start} must be word-aligned")]
    UnalignedStart { va_start: GuestPc },
    #[error("direct-mapped span {va_start}..+{byte_len:#x} overflows 32-bit virtual space")]
    AddressOverflow { va_start: GuestPc, byte_len: u32 },
    #[error("direct-mapped span {va_start}..{va_end} is outside KSEG0 RDRAM (0x80000000..0x80800000)")]
    NotDirectMappedKseg0 { va_start: GuestPc, va_end: GuestPc },
    #[error("direct-mapped physical start {physical_start:#010x} does not match KSEG0 VA {va_start} (expected {expected:#010x})")]
    PhysicalBackingMismatch {
        va_start: GuestPc,
        physical_start: u32,
        expected: u32,
    },
}

/// A validated, non-empty, word-aligned code span in KSEG0 RDRAM
/// (`0x8000_0000..0x8080_0000`) where `physical = virtual - 0x8000_0000`.
///
/// Direct-mapped overlay and boot-capture planners accept only this type so
/// KUSEG/KSEG2 or KSEG1 spans cannot silently enter direct-mapped runners.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DirectMappedSpan {
    va_start: GuestPc,
    byte_len: u32,
}

impl DirectMappedSpan {
    pub fn new(va_start: GuestPc, byte_len: u32) -> Result<Self, DirectMappedSpanError> {
        if byte_len == 0 || !byte_len.is_multiple_of(4) {
            return Err(DirectMappedSpanError::InvalidLength { byte_len });
        }
        if !va_start.is_instruction_aligned() {
            return Err(DirectMappedSpanError::UnalignedStart { va_start });
        }
        let va_end = va_start
            .get()
            .checked_add(byte_len)
            .ok_or(DirectMappedSpanError::AddressOverflow { va_start, byte_len })?;
        if va_start.get() < KSEG0_START || va_end > KSEG0_RDRAM_END {
            return Err(DirectMappedSpanError::NotDirectMappedKseg0 {
                va_start,
                va_end: GuestPc::new(va_end),
            });
        }
        Ok(Self { va_start, byte_len })
    }

    pub fn from_backed(
        va_start: GuestPc,
        physical_start: u32,
        byte_len: u32,
    ) -> Result<Self, DirectMappedSpanError> {
        let span = Self::new(va_start, byte_len)?;
        let expected = span.physical_start();
        if physical_start != expected {
            return Err(DirectMappedSpanError::PhysicalBackingMismatch {
                va_start,
                physical_start,
                expected,
            });
        }
        Ok(span)
    }

    pub const fn va_start(self) -> GuestPc {
        self.va_start
    }

    pub const fn va_end(self) -> GuestPc {
        GuestPc::new(self.va_start.get() + self.byte_len)
    }

    pub const fn physical_start(self) -> u32 {
        self.va_start.get() - KSEG0_START
    }

    pub const fn physical_end(self) -> u32 {
        self.physical_start() + self.byte_len
    }

    pub const fn byte_len(self) -> u32 {
        self.byte_len
    }

    pub const fn word_len(self) -> usize {
        (self.byte_len / 4) as usize
    }

    pub const fn va_range(self) -> Range<u32> {
        self.va_start.get()..self.va_end().get()
    }

    pub const fn physical_range(self) -> Range<u32> {
        self.physical_start()..self.physical_end()
    }

    pub fn to_backed_executable_span(self) -> BackedExecutableSpanV1 {
        BackedExecutableSpanV1::new(self.va_start, self.physical_start(), self.byte_len)
            .expect("DirectMappedSpan invariants imply valid BackedExecutableSpanV1")
    }
}

/// Why a virtual range cannot be represented as a [`TlbMappedSpan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TlbMappedSpanError {
    #[error("TLB-mapped span length must be nonzero and word-aligned, got {byte_len} bytes")]
    InvalidLength { byte_len: u32 },
    #[error("TLB-mapped span start {va_start} must be word-aligned")]
    UnalignedStart { va_start: GuestPc },
    #[error("TLB-mapped span {va_start}..+{byte_len:#x} overflows 32-bit virtual space")]
    AddressOverflow { va_start: GuestPc, byte_len: u32 },
    #[error("TLB-mapped span {va_start}..{va_end:#010x} enters direct-mapped KSEG0/KSEG1")]
    NotTlbMappedSegment { va_start: GuestPc, va_end: u64 },
}

/// A validated, non-empty, word-aligned code span wholly in a TLB-translated
/// segment: KUSEG (`0x0000_0000..0x8000_0000`) or KSEG2/KSEG3
/// (`0xc000_0000..=0xffff_ffff`).
///
/// Distinct from [`DirectMappedSpan`] so TLB-translated spans cannot be passed
/// to direct-mapped overlay or capture runners.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TlbMappedSpan {
    va_start: GuestPc,
    byte_len: u32,
}

impl TlbMappedSpan {
    pub fn new(va_start: GuestPc, byte_len: u32) -> Result<Self, TlbMappedSpanError> {
        if byte_len == 0 || !byte_len.is_multiple_of(4) {
            return Err(TlbMappedSpanError::InvalidLength { byte_len });
        }
        if !va_start.is_instruction_aligned() {
            return Err(TlbMappedSpanError::UnalignedStart { va_start });
        }
        let start = u64::from(va_start.get());
        let end = start + u64::from(byte_len);
        if end > 0x1_0000_0000 {
            return Err(TlbMappedSpanError::AddressOverflow { va_start, byte_len });
        }
        let in_kuseg = start < u64::from(KSEG0_START) && end <= u64::from(KSEG0_START);
        let in_kseg2 = start >= u64::from(KSEG2_START);
        if !in_kuseg && !in_kseg2 {
            return Err(TlbMappedSpanError::NotTlbMappedSegment {
                va_start,
                va_end: end,
            });
        }
        Ok(Self { va_start, byte_len })
    }

    pub const fn va_start(self) -> GuestPc {
        self.va_start
    }

    pub const fn byte_len(self) -> u32 {
        self.byte_len
    }

    pub const fn word_len(self) -> usize {
        (self.byte_len / 4) as usize
    }

    pub const fn is_kuseg(self) -> bool {
        self.va_start.get() < KSEG0_START
    }

    pub const fn is_kseg2(self) -> bool {
        self.va_start.get() >= KSEG2_START
    }

    pub const fn is_kseg1_va(va: u32) -> bool {
        va >= KSEG1_START && va < KSEG2_START
    }
}

/// Classification of a candidate executable span into either direct-mapped
/// KSEG0 RDRAM or TLB-translated KUSEG/KSEG2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AddressSpan {
    Direct(DirectMappedSpan),
    Tlb(TlbMappedSpan),
}

impl AddressSpan {
    /// Classify a candidate span with an explicit physical backing address.
    /// Returns `Ok(Direct(_))` only for KSEG0 RDRAM whose `physical_start`
    /// equals `va_start - 0x8000_0000`, `Ok(Tlb(_))` for KUSEG/KSEG2, and
    /// `Err(_)` for KSEG1, out-of-range RDRAM, misaligned bounds, or a KSEG0
    /// span whose physical backing contradicts direct mapping.
    pub fn classify_backed(
        va_start: GuestPc,
        physical_start: u32,
        byte_len: u32,
    ) -> Result<Self, DirectMappedSpanError> {
        if let Ok(direct) = DirectMappedSpan::from_backed(va_start, physical_start, byte_len) {
            return Ok(Self::Direct(direct));
        }
        if let Ok(tlb) = TlbMappedSpan::new(va_start, byte_len) {
            return Ok(Self::Tlb(tlb));
        }
        Err(DirectMappedSpan::from_backed(va_start, physical_start, byte_len).unwrap_err())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_origin_proven_classification_and_indexing_are_exhaustive() {
        for (index, origin) in CodeOrigin::ALL.into_iter().enumerate() {
            assert_eq!(origin.index(), index);
            assert_eq!(
                origin.is_proven(),
                matches!(origin, CodeOrigin::ProvenResident | CodeOrigin::ProvenOverlay)
            );
            assert!(!origin.as_str().is_empty());
        }
    }

    #[test]
    fn direct_and_tlb_spans_enforce_segment_boundaries() {
        let direct =
            DirectMappedSpan::from_backed(GuestPc::new(0x8000_1000), 0x0000_1000, 0x200).unwrap();
        assert_eq!(direct.physical_range(), 0x1000..0x1200);
        assert_eq!(direct.va_range(), 0x8000_1000..0x8000_1200);
        assert_eq!(direct.to_backed_executable_span().physical_start(), 0x1000);

        // KUSEG and KSEG2 are rejected by DirectMappedSpan and accepted by TlbMappedSpan.
        for mapped in [0x0040_0000, 0x7fff_f000, 0xc000_0000, 0xd000_1000] {
            let pc = GuestPc::new(mapped);
            assert!(DirectMappedSpan::new(pc, 0x100).is_err());
            let tlb = TlbMappedSpan::new(pc, 0x100).unwrap();
            assert_eq!(tlb.is_kuseg(), mapped < KSEG0_START);
            assert_eq!(tlb.is_kseg2(), mapped >= KSEG2_START);
            assert_eq!(
                AddressSpan::classify_backed(pc, 0x1000, 0x100),
                Ok(AddressSpan::Tlb(tlb))
            );
        }

        // KSEG1, out-of-RDRAM KSEG0, and mismatched physical backing are rejected by both.
        assert!(DirectMappedSpan::new(GuestPc::new(0xa000_1000), 0x100).is_err());
        assert!(TlbMappedSpan::new(GuestPc::new(0xa000_1000), 0x100).is_err());
        assert!(DirectMappedSpan::new(GuestPc::new(0x807f_ff00), 0x200).is_err());
        assert!(matches!(
            DirectMappedSpan::from_backed(GuestPc::new(0x8000_1000), 0x2000, 0x100),
            Err(DirectMappedSpanError::PhysicalBackingMismatch { .. })
        ));
        // Crossing from KUSEG into KSEG0 is rejected.
        assert!(TlbMappedSpan::new(GuestPc::new(0x7fff_ff00), 0x200).is_err());
    }
}
