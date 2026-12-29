//! Physical RDRAM coverage memory for the native raw-DPC backend.
//!
//! Public N64 Programming Manual section 15.5.6 defines RGBA16's visible
//! bit zero as coverage bit two; the remaining two bits live beside each
//! physical RDRAM halfword. A target key is therefore not the authority for
//! coverage: changing width or format does not move those physical bits.

use fn64_render_ir::PhysicalMemoryLayout;
use std::sync::Arc;

use super::{ColorTargetExtent, ColorTargetFormat, ColorTargetKey, TargetError};
use crate::Coverage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HiddenSample {
    visible: u16,
    bits: u8,
}
#[cfg(test)]
mod tests {
    use super::*;

    const RDRAM_BYTES: u32 = 0x80_0000;

    fn layout() -> PhysicalMemoryLayout {
        PhysicalMemoryLayout::try_new(RDRAM_BYTES).unwrap()
    }

    fn key(address: u32, width: u32, height: u32, format: ColorTargetFormat) -> ColorTargetKey {
        let layout = layout();
        ColorTargetKey::try_new(
            layout.address(address).unwrap(),
            ColorTargetExtent::try_new(width, height).unwrap(),
            format,
        )
        .unwrap()
    }

    fn rgba16_fixture(
        address: u32,
        width: u32,
        height: u32,
    ) -> (ColorTargetKey, Vec<u8>, ColorCoverageState) {
        let key = key(address, width, height, ColorTargetFormat::Rgba16);
        let pixels = key.extent().pixels() as usize;
        let mut bytes = Vec::with_capacity(pixels * 2);
        let mut cells = Vec::with_capacity(pixels);
        for index in 0..pixels {
            let count = (index % 8 + 1) as u8;
            let stored = Coverage::new(count).stored();
            let visible = ((index as u16) << 1) | u16::from((stored >> 2) & 1);
            bytes.extend_from_slice(&visible.to_be_bytes());
            cells.push(count);
        }
        (
            key,
            bytes,
            ColorCoverageState {
                cells: cells.into_boxed_slice(),
                unknown_cells: 0,
            },
        )
    }

    fn apply_scalar_rgba16(hidden: &mut RdramHiddenCoverage, first_address: u32, payload: &[u32]) {
        for (index, packed) in payload.iter().copied().enumerate() {
            let Some(sample) = RdramHiddenCoverage::decode(packed) else {
                continue;
            };
            hidden.insert(first_address + index as u32 * 2, sample);
        }
    }

    #[test]
    fn packed_rgba16_publication_is_page_local_and_matches_scalar_oracle() {
        let (key, bytes, coverage) = rgba16_fixture(0, 480, 240);
        let publication = HiddenCoveragePublication::try_new(key, &bytes, &coverage).unwrap();
        let (runs, payload) = publication.structural_counts();
        assert_eq!(runs, 29);
        assert_eq!(payload, 480 * 240);

        let scalar_payload = publication.payload.to_vec();
        let mut packed = RdramHiddenCoverage::new(layout());
        publication.apply(&mut packed);
        let mut scalar = RdramHiddenCoverage::new(layout());
        apply_scalar_rgba16(&mut scalar, 0, &scalar_payload);
        assert_eq!(packed, scalar);
    }

    #[test]
    fn packed_publication_preserves_unknown_last_write_and_cow_snapshot_semantics() {
        let target_key = key(0x1ffe, 3, 1, ColorTargetFormat::Rgba16);
        let initial_bytes = [0x12, 0x35, 0x22, 0x22, 0x32, 0x30];
        let initial = ColorCoverageState {
            cells: vec![8, 4, 2].into_boxed_slice(),
            unknown_cells: 0,
        };
        let mut hidden = RdramHiddenCoverage::new(layout());
        HiddenCoveragePublication::try_new(target_key, &initial_bytes, &initial)
            .unwrap()
            .apply(&mut hidden);
        let snapshot = hidden.clone();

        let later_bytes = [0x44, 0x45, 0x54, 0x52, 0x64, 0x60];
        let later_cells = [8, 4, 0];
        let final_bytes = [0x74, 0x75];
        let final_cells = [8];
        HiddenCoveragePublication::try_from_fragments(
            target_key,
            [
                (0, later_bytes.as_slice(), later_cells.as_slice()),
                (2, final_bytes.as_slice(), final_cells.as_slice()),
            ],
        )
        .unwrap()
        .apply(&mut hidden);

        assert_eq!(snapshot.rgba16_coverage(0x1ffe, 0x1235).count(), 8);
        assert_eq!(snapshot.rgba16_coverage(0x2000, 0x2222).count(), 4);
        assert_eq!(hidden.rgba16_coverage(0x1ffe, 0x4445).count(), 8);
        assert_eq!(hidden.rgba16_coverage(0x2000, 0x7475).count(), 8);
        assert_eq!(hidden.rgba16_coverage(0x2002, 0x3230).count(), 2);
        assert_eq!(snapshot.rgba16_coverage(0x2002, 0x3230).count(), 2);

        let unknown_key = key(0x3000, 1, 1, ColorTargetFormat::Rgba16);
        let unknown = ColorCoverageState::unknown(unknown_key.extent());
        let mut absent = RdramHiddenCoverage::new(layout());
        HiddenCoveragePublication::try_new(unknown_key, &[0, 0], &unknown)
            .unwrap()
            .apply(&mut absent);
        assert!(!absent.contains(0x3000));
        assert!(absent.pages.is_empty());
    }

    #[test]
    fn a_fully_known_plane_never_resolves_the_hidden_view() {
        let (key, bytes, mut coverage) = rgba16_fixture(0x1000, 4, 2);
        let before = coverage.clone();
        coverage.reconcile_unknown_from_hidden(
            || -> &RdramHiddenCoverage { panic!("a known plane resolved hidden coverage") },
            key,
            &bytes,
        );
        assert_eq!(coverage, before);
    }

    #[test]
    fn an_unknown_rgba32_plane_reconciles_without_the_hidden_view() {
        let key = key(0x2000, 2, 1, ColorTargetFormat::Rgba32);
        let bytes = [0, 0, 0, 0xe0, 0, 0, 0, 0x20];
        let mut coverage = ColorCoverageState::unknown(key.extent());
        coverage.reconcile_unknown_from_hidden(
            || -> &RdramHiddenCoverage { panic!("RGBA32 coverage resolved hidden coverage") },
            key,
            &bytes,
        );
        assert_eq!(coverage.cells(), &[8, 2]);
        assert_eq!(coverage.unknown_cells(), 0);
    }

    #[test]
    fn an_unknown_rgba16_plane_resolves_the_hidden_view_once() {
        let (key, bytes, known) = rgba16_fixture(0x3000, 4, 2);
        let mut hidden = RdramHiddenCoverage::new(layout());
        HiddenCoveragePublication::try_new(key, &bytes, &known)
            .unwrap()
            .apply(&mut hidden);
        let mut coverage = ColorCoverageState::unknown(key.extent());
        let mut resolved = 0;
        coverage.reconcile_unknown_from_hidden(
            || {
                resolved += 1;
                &hidden
            },
            key,
            &bytes,
        );
        assert_eq!(resolved, 1);
        assert_eq!(coverage, known);
    }

    #[test]
    fn a_partly_known_rgba16_plane_keeps_its_known_cells() {
        let (key, bytes, projected) = rgba16_fixture(0x5000, 4, 2);
        let mut hidden = RdramHiddenCoverage::new(layout());
        HiddenCoveragePublication::try_new(key, &bytes, &projected)
            .unwrap()
            .apply(&mut hidden);
        let mut coverage = ColorCoverageState::unknown(key.extent());
        assert_ne!(projected.cells()[0], 5);
        coverage.set_exact(0, Coverage::new(5));
        let mut resolved = 0;
        coverage.reconcile_unknown_from_hidden(
            || {
                resolved += 1;
                &hidden
            },
            key,
            &bytes,
        );
        assert_eq!(resolved, 1);
        assert_eq!(coverage.cells()[0], 5);
        assert_eq!(&coverage.cells()[1..], &projected.cells()[1..]);
        assert_eq!(coverage.unknown_cells(), 0);
    }

    #[test]
    #[should_panic(expected = "assertion `left == right` failed")]
    fn a_fully_known_plane_still_rejects_mis_sized_seed_bytes() {
        let (key, bytes, mut coverage) = rgba16_fixture(0x6000, 4, 2);
        coverage.reconcile_unknown_from_hidden(
            || -> &RdramHiddenCoverage { panic!("a known plane resolved hidden coverage") },
            key,
            &bytes[..bytes.len() - 2],
        );
    }

    #[test]
    fn intensity_odd_base_updates_both_physical_halfwords() {
        let mut hidden = RdramHiddenCoverage::new(layout());
        for address in [0x4000, 0x4002] {
            hidden.insert(
                address,
                HiddenSample {
                    visible: 0x1235,
                    bits: 2,
                },
            );
        }
        let key = key(0x4001, 2, 1, ColorTargetFormat::Index8);
        let bytes = [0xab, 0xcd];
        HiddenCoveragePublication::try_new(key, &bytes, &hidden.project(key, &bytes))
            .unwrap()
            .apply(&mut hidden);
        assert_eq!(hidden.get(0x4000).unwrap().visible, 0x12ab);
        assert_eq!(hidden.get(0x4002).unwrap().visible, 0xcd35);
    }

    #[test]
    fn intensity_writes_preserve_hidden_bits_and_untouched_byte_lanes() {
        let mut hidden = RdramHiddenCoverage::new(layout());
        for address in [0x4000, 0x4002] {
            hidden.insert(
                address,
                HiddenSample {
                    visible: 0x1235,
                    bits: 2,
                },
            );
        }
        let key = key(0x4000, 8, 1, ColorTargetFormat::Index8);
        HiddenCoveragePublication::try_from_fragments(key, [(1, &[0xab, 0xcd][..], &[8, 8][..])])
            .unwrap()
            .apply(&mut hidden);
        assert_eq!(
            hidden.get(0x4000),
            Some(HiddenSample {
                visible: 0x12ab,
                bits: 2
            })
        );
        assert_eq!(
            hidden.get(0x4002),
            Some(HiddenSample {
                visible: 0xcd35,
                bits: 2
            })
        );
        assert_eq!(hidden.project(key, &[0; 8]).cells(), &[8; 8]);
    }

    #[test]
    fn rgba32_refreshes_only_existing_visible_markers() {
        let mut hidden = RdramHiddenCoverage::new(layout());
        hidden.insert(
            0x4000,
            HiddenSample {
                visible: 0x1235,
                bits: 2,
            },
        );
        let snapshot = hidden.clone();
        let key = key(0x4000, 1, 1, ColorTargetFormat::Rgba32);
        let bytes = [0xab, 0xcd, 0xef, 0x01];
        let coverage = ColorCoverageState {
            cells: vec![8].into_boxed_slice(),
            unknown_cells: 0,
        };
        HiddenCoveragePublication::try_new(key, &bytes, &coverage)
            .unwrap()
            .apply(&mut hidden);

        assert_eq!(
            hidden.get(0x4000),
            Some(HiddenSample {
                visible: 0xabcd,
                bits: 2
            })
        );
        assert_eq!(hidden.get(0x4002), None);
        assert_eq!(
            snapshot.get(0x4000),
            Some(HiddenSample {
                visible: 0x1235,
                bits: 2
            })
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HiddenCoverageRunKind {
    Rgba16,
    Visible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HiddenCoverageRun {
    first_slot: usize,
    payload_start: usize,
    payload_len: usize,
    kind: HiddenCoverageRunKind,
}

/// A fully checked, sealed physical hidden-memory update. Construction
/// performs every fallible invariant check before the guest commit boundary;
/// applying it only writes already validated operations.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HiddenCoveragePublication {
    runs: Arc<[HiddenCoverageRun]>,
    payload: Arc<[u32]>,
}

impl HiddenCoveragePublication {
    pub(crate) fn try_new(
        key: ColorTargetKey,
        bytes: &[u8],
        coverage: &ColorCoverageState,
    ) -> Result<Self, TargetError> {
        let expected_bytes = key.raster_bytes();
        if bytes.len() != expected_bytes {
            return Err(TargetError::HiddenCoverageByteLengthMismatch {
                key,
                expected: expected_bytes,
                actual: bytes.len(),
            });
        }
        let expected_cells = key.extent().pixels() as usize;
        if coverage.cells.len() != expected_cells {
            return Err(TargetError::HiddenCoverageCellCountMismatch {
                key,
                expected: expected_cells,
                actual: coverage.cells.len(),
            });
        }

        let resident = key.range().len() as usize;
        let cells = resident / key.format().bytes_per_pixel() as usize;
        Self::try_from_fragments(key, [(0, &bytes[..resident], &coverage.cells[..cells])])
    }

    /// Seals hidden-memory effects for only the journal-declared byte runs of
    /// a sparse color checkpoint. Hidden-only CLR_ON_CVG effects still belong
    /// to those runs; pixels outside them were never executed by the member.
    pub(crate) fn try_from_fragments<'a>(
        key: ColorTargetKey,
        fragments: impl IntoIterator<Item = (usize, &'a [u8], &'a [u8])>,
    ) -> Result<Self, TargetError> {
        let target_bytes = key.range().len() as usize;
        let bytes_per_pixel = key.format().bytes_per_pixel() as usize;
        let mut runs = Vec::new();
        let mut payload = Vec::new();
        for (byte_start, bytes, coverage) in fragments {
            let byte_end = byte_start.checked_add(bytes.len()).ok_or(
                TargetError::HiddenCoverageFragmentOutsideTarget {
                    key,
                    start: byte_start,
                    len: bytes.len(),
                },
            )?;
            if !byte_start.is_multiple_of(bytes_per_pixel)
                || !bytes.len().is_multiple_of(bytes_per_pixel)
                || byte_end > target_bytes
            {
                return Err(TargetError::HiddenCoverageFragmentOutsideTarget {
                    key,
                    start: byte_start,
                    len: bytes.len(),
                });
            }
            let expected_cells = bytes.len() / bytes_per_pixel;
            if coverage.len() != expected_cells {
                return Err(TargetError::HiddenCoverageCellCountMismatch {
                    key,
                    expected: expected_cells,
                    actual: coverage.len(),
                });
            }
            if bytes.is_empty() {
                continue;
            }
            let first_pixel = byte_start / bytes_per_pixel;
            let physical_start = key.address().get() as usize + byte_start;
            let physical_end = physical_start + bytes.len();
            let first_slot = physical_start / 2;
            payload.reserve(match key.format() {
                ColorTargetFormat::Index8 => physical_end.div_ceil(2) - first_slot,
                ColorTargetFormat::Rgba16 => expected_cells,
                ColorTargetFormat::Rgba32 => bytes.len() / 2,
            });
            let fragment_payload_start = payload.len();
            match key.format() {
                ColorTargetFormat::Index8 => {
                    // As in reference framebuffer_io, refresh the visible
                    // halfwords without replacing hidden bits. Sparse writes
                    // may touch only one byte. The payload's upper half is
                    // the mask of visible bits to preserve.
                    for slot in first_slot..physical_end.div_ceil(2) {
                        let mut update = 0xffff_0000;
                        for lane in 0..2 {
                            let offset = slot * 2 + lane;
                            if (physical_start..physical_end).contains(&offset) {
                                let shift = 8 * (1 - lane);
                                update &= !(0xff << (16 + shift));
                                update |= u32::from(bytes[offset - physical_start]) << shift;
                            }
                        }
                        payload.push(update);
                    }
                }
                ColorTargetFormat::Rgba16 => {
                    for (index, (pixel, count)) in bytes
                        .chunks_exact(2)
                        .zip(coverage.iter().copied())
                        .enumerate()
                    {
                        let target_index = first_pixel + index;
                        if count == 0 {
                            payload.push(RdramHiddenCoverage::EMPTY);
                            continue;
                        }
                        if count > 8 {
                            return Err(TargetError::HiddenCoverageCountInvalid {
                                key,
                                index: target_index,
                                count,
                            });
                        }
                        let visible = u16::from_be_bytes([pixel[0], pixel[1]]);
                        let stored = Coverage::new(count).stored();
                        let expected_visible = (stored >> 2) & 1;
                        let actual_visible = (visible & 1) as u8;
                        if actual_visible != expected_visible {
                            return Err(TargetError::HiddenCoverageVisibleBitMismatch {
                                key,
                                index: target_index,
                                count,
                                expected: expected_visible,
                                actual: actual_visible,
                            });
                        }
                        payload.push(RdramHiddenCoverage::encode(HiddenSample {
                            visible,
                            bits: stored & 3,
                        }));
                    }
                }
                ColorTargetFormat::Rgba32 => {
                    for bytes in bytes.chunks_exact(2) {
                        payload.push(u32::from(u16::from_be_bytes([bytes[0], bytes[1]])));
                    }
                }
            }
            let fragment_payload_len = payload.len() - fragment_payload_start;
            let kind = match key.format() {
                ColorTargetFormat::Rgba16 => HiddenCoverageRunKind::Rgba16,
                ColorTargetFormat::Index8 | ColorTargetFormat::Rgba32 => {
                    HiddenCoverageRunKind::Visible
                }
            };
            let mut offset = 0;
            while offset < fragment_payload_len {
                let slot = first_slot + offset;
                let page_remaining =
                    RdramHiddenCoverage::PAGE_SLOTS - slot % RdramHiddenCoverage::PAGE_SLOTS;
                let len = page_remaining.min(fragment_payload_len - offset);
                runs.push(HiddenCoverageRun {
                    first_slot: slot,
                    payload_start: fragment_payload_start + offset,
                    payload_len: len,
                    kind,
                });
                offset += len;
            }
        }
        Ok(Self {
            runs: runs.into(),
            payload: payload.into(),
        })
    }

    pub(crate) fn apply_ref(&self, hidden: &mut RdramHiddenCoverage) {
        for run in self.runs.iter() {
            let source = &self.payload[run.payload_start..run.payload_start + run.payload_len];
            match run.kind {
                HiddenCoverageRunKind::Rgba16 => hidden.apply_rgba16_run(run.first_slot, source),
                HiddenCoverageRunKind::Visible => hidden.apply_visible_run(run.first_slot, source),
            }
        }
    }

    pub(crate) fn apply(self, hidden: &mut RdramHiddenCoverage) {
        self.apply_ref(hidden);
    }

    #[cfg(test)]
    pub(crate) fn structural_counts(&self) -> (usize, usize) {
        (self.runs.len(), self.payload.len())
    }
}

/// Lazy dense storage indexed by physical RDRAM halfword.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RdramHiddenCoverage {
    layout: PhysicalMemoryLayout,
    pages: Vec<Option<Arc<[u32; Self::PAGE_SLOTS]>>>,
}

impl RdramHiddenCoverage {
    const EMPTY: u32 = u32::MAX;
    // One page is 16 KiB. A task-private registry snapshot clones only the
    // Arc table, then copies physical coverage pages it actually writes.
    // A single dense allocation made the first sparse publication of every
    // task copy all 16 MiB of hidden state for an 8 MiB RDRAM layout.
    const PAGE_SLOTS: usize = 4096;

    pub(crate) fn new(layout: PhysicalMemoryLayout) -> Self {
        Self {
            layout,
            pages: Vec::new(),
        }
    }

    pub(super) fn encode_pages(&self, out: &mut Vec<u8>) {
        use fn64_runtime::state_codec::StateCodec;
        let live = || self.pages.iter().enumerate().filter_map(|(i, page)| Some((i, page.as_ref()?)));
        live().count().encode(out);
        for (index, page) in live() {
            index.encode(out);
            page.encode(out);
        }
    }

    pub(super) fn pages_shape(out: &mut String) {
        use fn64_runtime::state_codec::StateCodec;
        out.push_str("coverage:");
        Vec::<(usize, [u32; Self::PAGE_SLOTS])>::shape(out);
        out.push(',');
    }

    pub(super) fn decode_pages(
        layout: PhysicalMemoryLayout,
        input: &mut fn64_runtime::state_codec::StateReader<'_>,
    ) -> Result<Self, fn64_runtime::state_codec::StateDecodeError> {
        use fn64_runtime::state_codec::{StateCodec, StateDecodeError};
        let mut coverage = Self::new(layout);
        for _ in 0..usize::decode(input)? {
            coverage.ensure_storage();
            let index = usize::decode(input)?;
            let page = <[u32; Self::PAGE_SLOTS]>::decode(input)?;
            *coverage.pages.get_mut(index).ok_or(StateDecodeError::InvalidValue {
                what: "hidden coverage page",
                value: index as u64,
            })? = Some(Arc::new(page));
        }
        Ok(coverage)
    }

    fn slot(&self, address: u32) -> Option<usize> {
        if address & 1 != 0 || address >= self.layout.bytes() {
            return None;
        }
        Some(address as usize >> 1)
    }

    fn decode(packed: u32) -> Option<HiddenSample> {
        (packed != Self::EMPTY).then_some(HiddenSample {
            visible: packed as u16,
            bits: ((packed >> 16) & 3) as u8,
        })
    }

    fn encode(sample: HiddenSample) -> u32 {
        u32::from(sample.visible) | (u32::from(sample.bits & 3) << 16)
    }

    fn ensure_storage(&mut self) {
        if self.pages.is_empty() {
            let halfwords = self.layout.bytes() as usize / 2;
            self.pages
                .resize_with(halfwords.div_ceil(Self::PAGE_SLOTS), || None);
        }
    }

    fn get(&self, address: u32) -> Option<HiddenSample> {
        let slot = self.slot(address)?;
        let page = self.pages.get(slot / Self::PAGE_SLOTS)?.as_ref()?;
        Self::decode(page[slot % Self::PAGE_SLOTS])
    }

    /// Whether both snapshots hold the same samples for every halfword in
    /// `bytes`. Snapshots share untouched pages, so this usually compares
    /// pointers. An absent page and an all-empty one count as different.
    pub(crate) fn same_samples(&self, other: &Self, bytes: std::ops::Range<usize>) -> bool {
        if self.layout != other.layout {
            return false;
        }
        let slots = bytes.start / 2..bytes.end.div_ceil(2);
        (slots.start / Self::PAGE_SLOTS..slots.end.div_ceil(Self::PAGE_SLOTS)).all(|index| {
            let page = |coverage: &Self| coverage.pages.get(index).and_then(Clone::clone);
            match (page(self), page(other)) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    let base = index * Self::PAGE_SLOTS;
                    let within = slots.start.max(base) - base
                        ..slots.end.min(base + Self::PAGE_SLOTS) - base;
                    Arc::ptr_eq(&a, &b) || a[within.clone()] == b[within]
                }
                _ => false,
            }
        })
    }

    #[cfg(test)]
    fn insert(&mut self, address: u32, sample: HiddenSample) {
        let slot = self.slot(address).unwrap_or_else(|| {
            panic!("hidden coverage address must be an in-range halfword: {address:#010x}")
        });
        self.ensure_storage();
        let page = self.pages[slot / Self::PAGE_SLOTS]
            .get_or_insert_with(|| Arc::new([Self::EMPTY; Self::PAGE_SLOTS]));
        Arc::make_mut(page)[slot % Self::PAGE_SLOTS] = Self::encode(sample);
    }

    fn apply_rgba16_run(&mut self, first_slot: usize, source: &[u32]) {
        debug_assert!(!source.is_empty());
        debug_assert_eq!(
            first_slot / Self::PAGE_SLOTS,
            (first_slot + source.len() - 1) / Self::PAGE_SLOTS
        );
        if source.iter().all(|packed| *packed == Self::EMPTY) {
            return;
        }
        self.ensure_storage();
        let page_index = first_slot / Self::PAGE_SLOTS;
        let page_offset = first_slot % Self::PAGE_SLOTS;
        let page =
            self.pages[page_index].get_or_insert_with(|| Arc::new([Self::EMPTY; Self::PAGE_SLOTS]));
        let destination = &mut Arc::make_mut(page)[page_offset..page_offset + source.len()];
        if source.iter().all(|packed| *packed != Self::EMPTY) {
            destination.copy_from_slice(source);
        } else {
            for (destination, packed) in destination.iter_mut().zip(source.iter().copied()) {
                if packed != Self::EMPTY {
                    *destination = packed;
                }
            }
        }
    }

    fn apply_visible_run(&mut self, first_slot: usize, source: &[u32]) {
        debug_assert!(!source.is_empty());
        debug_assert_eq!(
            first_slot / Self::PAGE_SLOTS,
            (first_slot + source.len() - 1) / Self::PAGE_SLOTS
        );
        let page_index = first_slot / Self::PAGE_SLOTS;
        let page_offset = first_slot % Self::PAGE_SLOTS;
        let Some(page) = self.pages.get(page_index).and_then(Option::as_ref) else {
            return;
        };
        let range = page_offset..page_offset + source.len();
        if page[range.clone()]
            .iter()
            .all(|packed| *packed == Self::EMPTY)
        {
            return;
        }
        let page = self.pages[page_index]
            .as_mut()
            .expect("the immutable preflight observed this hidden page");
        for (destination, visible) in Arc::make_mut(page)[range]
            .iter_mut()
            .zip(source.iter().copied())
        {
            if *destination != Self::EMPTY {
                let preserve = 0x0003_0000 | (visible >> 16);
                *destination = (*destination & preserve) | (visible & 0xffff);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, address: u32) -> bool {
        self.get(address).is_some()
    }

    pub(crate) fn rgba16_coverage(&self, address: u32, visible: u16) -> Coverage {
        let hidden = self
            .get(address)
            .filter(|sample| sample.visible == visible)
            .map(|sample| sample.bits)
            .unwrap_or_else(|| if visible & 1 == 0 { 0 } else { 3 });
        Coverage::from_stored((((visible & 1) as u8) << 2) | hidden)
    }

    pub(crate) fn project(&self, key: ColorTargetKey, bytes: &[u8]) -> ColorCoverageState {
        assert_eq!(bytes.len(), key.raster_bytes());
        let cells: Vec<u8> = match key.format() {
            ColorTargetFormat::Index8 => vec![Coverage::FULL.count(); bytes.len()],
            ColorTargetFormat::Rgba16 => bytes
                .chunks_exact(2)
                .enumerate()
                .map(|(index, pixel)| {
                    let address = key.address().get() + (index as u32) * 2;
                    self.rgba16_coverage(address, u16::from_be_bytes([pixel[0], pixel[1]]))
                        .count()
                })
                .collect(),
            ColorTargetFormat::Rgba32 => bytes
                .chunks_exact(4)
                .map(|pixel| Coverage::from_stored(pixel[3] >> 5).count())
                .collect(),
        };
        ColorCoverageState {
            cells: cells.into_boxed_slice(),
            unknown_cells: 0,
        }
    }

    /// Publishes every known target-local coverage cell into physical hidden
    /// memory. Unknown cells are deliberately skipped: a partial new target
    /// cannot manufacture hidden bits for bytes it did not write.
    #[cfg(test)]
    pub(crate) fn publish(
        &mut self,
        key: ColorTargetKey,
        bytes: &[u8],
        coverage: &ColorCoverageState,
    ) -> Result<(), TargetError> {
        HiddenCoveragePublication::try_new(key, bytes, coverage)?.apply(self);
        Ok(())
    }
}

/// Transaction-local projection of physical coverage for one target.
/// Zero is the explicit unknown sentinel; exact sample populations are 1..=8.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ColorCoverageState {
    pub(super) cells: Box<[u8]>,
    unknown_cells: usize,
}

impl ColorCoverageState {
    pub(crate) fn len(&self) -> usize {
        self.cells.len()
    }

    pub(crate) fn cells(&self) -> &[u8] {
        &self.cells
    }

    pub(crate) fn unknown(extent: ColorTargetExtent) -> Self {
        let unknown_cells = extent.pixels() as usize;
        Self {
            cells: vec![0; unknown_cells].into_boxed_slice(),
            unknown_cells,
        }
    }

    /// Moves the plane out of its exclusive owner. The owner must restore it
    /// before exposing the target or discard the incomplete task.
    pub(crate) fn take_plane(&mut self) -> Self {
        core::mem::replace(
            self,
            Self {
                cells: Box::default(),
                unknown_cells: 0,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn exact(&self, pixel: usize) -> Option<Coverage> {
        let count = *self.cells.get(pixel)?;
        (count != 0).then(|| Coverage::new(count))
    }

    #[cfg(test)]
    pub(crate) const fn unknown_cells(&self) -> usize {
        self.unknown_cells
    }

    pub(crate) fn set_exact(&mut self, pixel: usize, coverage: Coverage) {
        assert!(
            coverage.count() != 0,
            "zero fragment coverage is never stored"
        );
        if self.cells[pixel] == 0 {
            self.unknown_cells -= 1;
        }
        self.cells[pixel] = coverage.count();
    }

    pub(crate) fn fill_exact_range(&mut self, start: usize, len: usize, coverage: Coverage) {
        let count = coverage.count();
        assert!(count != 0, "zero fragment coverage is never stored");
        let slice = &mut self.cells[start..start + len];
        if self.unknown_cells != 0 {
            let newly_known = slice.iter().filter(|&&c| c == 0).count();
            self.unknown_cells -= newly_known;
        }
        slice.fill(count);
    }

    pub(crate) fn fill_exact_alternating(
        &mut self,
        start: usize,
        len: usize,
        first: Coverage,
        second: Coverage,
    ) {
        let c0 = first.count();
        let c1 = second.count();
        assert!(c0 != 0 && c1 != 0, "zero fragment coverage is never stored");
        let slice = &mut self.cells[start..start + len];
        if self.unknown_cells != 0 {
            let newly_known = slice.iter().filter(|&&c| c == 0).count();
            self.unknown_cells -= newly_known;
        }
        let pair = [c0, c1];
        let mut chunks = slice.chunks_exact_mut(2);
        for chunk in &mut chunks {
            chunk.copy_from_slice(&pair);
        }
        if let Some(last) = chunks.into_remainder().first_mut() {
            *last = c0;
        }
    }

    pub(crate) fn cells_mut(&mut self) -> &mut [u8] {
        assert_eq!(
            self.unknown_cells, 0,
            "raster mutation requires a fully reconciled coverage plane"
        );
        &mut self.cells
    }

    /// Reconciles any unknown cells against physical hidden coverage memory,
    /// preserving exact 3-bit RGBA16 counts across Fill, Texrect, and
    /// depth-enabled RawTriangle packets. `hidden` runs only when an unknown
    /// RGBA16 cell will read it: resolving a transaction's view re-seals every
    /// prior target, which dominated raw-DPC execution when done eagerly.
    pub(crate) fn reconcile_unknown_from_hidden<H>(
        &mut self,
        hidden: impl FnOnce() -> H,
        key: ColorTargetKey,
        bytes: &[u8],
    ) where
        H: core::ops::Deref<Target = RdramHiddenCoverage>,
    {
        assert_eq!(bytes.len(), key.raster_bytes());
        // At a packet or target switch reference load_color_image imports
        // Index8 as fully covered, even when the bytes stayed resident.
        if key.format() == ColorTargetFormat::Index8 {
            self.cells.fill(Coverage::FULL.count());
            self.unknown_cells = 0;
            return;
        }
        if self.unknown_cells == 0 {
            return;
        }
        let hidden = match key.format() {
            ColorTargetFormat::Rgba16 => Some(hidden()),
            ColorTargetFormat::Index8 | ColorTargetFormat::Rgba32 => None,
        };
        let base = key.address().get();
        for (index, cell) in self.cells.iter_mut().enumerate() {
            if *cell != 0 {
                continue;
            }
            *cell = match key.format() {
                ColorTargetFormat::Index8 => Coverage::FULL.count(),
                ColorTargetFormat::Rgba16 => {
                    let visible = u16::from_be_bytes([bytes[index * 2], bytes[index * 2 + 1]]);
                    hidden
                        .as_deref()
                        .expect("an RGBA16 target resolved its hidden view above")
                        .rgba16_coverage(base + (index as u32) * 2, visible)
                        .count()
                }
                ColorTargetFormat::Rgba32 => {
                    Coverage::from_stored(bytes[index * 4 + 3] >> 5).count()
                }
            };
        }
        self.unknown_cells = 0;
    }

    /// An incoming CPU halfword write replicates its low bit into both
    /// hidden bits (Programming Manual 15.5.6, RDP-SILICON-VECTORS).
    pub(super) fn seed_pixel(format: ColorTargetFormat, bytes: &[u8]) -> Coverage {
        match format {
            ColorTargetFormat::Index8 => Coverage::FULL,
            ColorTargetFormat::Rgba16 => Coverage::from_stored((bytes[1] & 1) * 7),
            ColorTargetFormat::Rgba32 => Coverage::from_stored(bytes[3] >> 5),
        }
    }

    /// Production projects physical hidden memory before rasterization.
    /// Standalone callers can also begin a target from a CPU byte seed.
    pub(super) fn for_draw(prior: Option<Self>, key: ColorTargetKey, bytes: &[u8]) -> Self {
        let mut plane = prior.unwrap_or_else(|| Self::unknown(key.extent()));
        assert_eq!(plane.len(), key.extent().pixels() as usize);
        plane.reconcile_unknown_visible(key, bytes);
        plane
    }

    pub(crate) fn reconcile_unknown_visible(&mut self, key: ColorTargetKey, bytes: &[u8]) {
        assert_eq!(bytes.len(), key.raster_bytes());
        if self.unknown_cells == 0 {
            return;
        }
        let stride = key.format().bytes_per_pixel() as usize;
        for (cell, pixel) in self.cells.iter_mut().zip(bytes.chunks_exact(stride)) {
            if *cell == 0 {
                *cell = Self::seed_pixel(key.format(), pixel).count();
            }
        }
        self.unknown_cells = 0;
    }

    pub(super) fn copy_patch(&mut self, pixel_start: usize, patch: &[u8]) {
        let pixel_end = pixel_start + patch.len();
        let destination = &mut self.cells[pixel_start..pixel_end];
        for (cell, exact) in destination.iter_mut().zip(patch.iter().copied()) {
            match (*cell == 0, exact == 0) {
                (true, false) => self.unknown_cells -= 1,
                (false, true) => self.unknown_cells += 1,
                _ => {}
            }
            *cell = exact;
        }
    }

    pub(super) fn cells_for_byte_range(
        &self,
        key: ColorTargetKey,
        byte_start: usize,
        byte_len: usize,
    ) -> &[u8] {
        let bpp = key.format().bytes_per_pixel() as usize;
        assert!(byte_start.is_multiple_of(bpp));
        assert!(byte_len.is_multiple_of(bpp));
        let start = byte_start / bpp;
        let end = start + byte_len / bpp;
        &self.cells[start..end]
    }
}
