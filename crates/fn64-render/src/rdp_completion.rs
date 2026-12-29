//! Backend-neutral inspection of the public RDP completion command.
//!
//! Widths follow SGI *RDP Command Summary* Table 11, extended over the
//! command ids Table 11 leaves unlisted by the N64brew RDP command table,
//! which documents them as *No Operation*. Triangle coefficient payloads are
//! skipped structurally so an arbitrary coefficient byte cannot impersonate a
//! command opcode.

use crate::{DpFullSyncStatus, RenderError};

/// RDP-native command ids (bits 61:56), NOT the `0xc0`-based GBI spellings.
/// The GBI names differ by exactly that prefix: `G_TEXRECT` is `0xe4` and is
/// this `0x24` with bits 63:62 set. Widths are matched against the masked
/// command so every spelling resolves to the same entry.
const RDP_TEXRECT: u8 = 0x24;
const RDP_TEXRECTFLIP: u8 = 0x25;
const RDP_SYNC_LOAD: u8 = 0x26;
const RDP_SYNC_PIPE: u8 = 0x27;
const RDP_SYNC_TILE: u8 = 0x28;
const RDP_SYNC_FULL: u8 = 0x29;
const RDP_FILL_RECTANGLE: u8 = 0x36;

/// Structural counts for the eight public raw-triangle command layouts.
///
/// The index is the opcode's low three flag bits: depth is bit zero,
/// texture is bit one, and shade is bit two. These are wire facts only. They
/// do not claim that a triangle was admitted, rasterized, or wrote a pixel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawRdpTriangleCommandCounts {
    variants: [usize; 8],
}

impl RawRdpTriangleCommandCounts {
    pub fn total(self) -> usize {
        self.variants.iter().sum()
    }

    pub const fn variant(self, shaded: bool, textured: bool, depth: bool) -> usize {
        self.variants[((shaded as usize) << 2) | ((textured as usize) << 1) | depth as usize]
    }
}

/// Structural rectangle-command counts from one raw RDP stream.
///
/// A texture rectangle is counted once even though a backend may later lower
/// it into two triangles. No area is derived here: rectangle rounding and
/// clipping require durable RDP state this scanner intentionally does not own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawRdpRectangleCommandCounts {
    texture: usize,
    texture_flipped: usize,
    fill: usize,
}

impl RawRdpRectangleCommandCounts {
    pub const fn texture(self) -> usize {
        self.texture
    }

    pub const fn texture_flipped(self) -> usize {
        self.texture_flipped
    }

    pub const fn fill(self) -> usize {
        self.fill
    }

    pub const fn total(self) -> usize {
        self.texture + self.texture_flipped + self.fill
    }
}

/// Structural counts for the four public RDP synchronization commands.
///
/// These are decoded sites, not evidence that a pipeline barrier completed or
/// that a DP interrupt was raised or observed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawRdpSyncSiteCounts {
    load: usize,
    pipe: usize,
    tile: usize,
    full: usize,
}

impl RawRdpSyncSiteCounts {
    pub const fn load(self) -> usize {
        self.load
    }

    pub const fn pipe(self) -> usize {
        self.pipe
    }

    pub const fn tile(self) -> usize {
        self.tile
    }

    pub const fn full(self) -> usize {
        self.full
    }

    pub const fn total(self) -> usize {
        self.load + self.pipe + self.tile + self.full
    }
}

/// Backend-neutral structural workload observed in whole raw RDP commands.
///
/// This is deliberately smaller than an execution-cost estimate. It knows
/// exact command boundaries, wire bytes, triangle layouts, rectangle command
/// kinds, and synchronization sites. It does not own durable `OtherMode`,
/// scissor, color-target geometry, or backend admission, so it makes no cycle,
/// pixel, area, timing, or execution claim.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawRdpStructuralWorkload {
    command_count: usize,
    wire_bytes: usize,
    triangles: RawRdpTriangleCommandCounts,
    rectangles: RawRdpRectangleCommandCounts,
    sync_sites: RawRdpSyncSiteCounts,
}

impl RawRdpStructuralWorkload {
    pub const fn command_count(self) -> usize {
        self.command_count
    }

    pub const fn wire_bytes(self) -> usize {
        self.wire_bytes
    }

    pub const fn triangles(self) -> RawRdpTriangleCommandCounts {
        self.triangles
    }

    pub const fn rectangles(self) -> RawRdpRectangleCommandCounts {
        self.rectangles
    }

    pub const fn sync_sites(self) -> RawRdpSyncSiteCounts {
        self.sync_sites
    }

    /// Sum two disjoint command ranges' structural counts, e.g. every member
    /// of one RSP task batch. Counts are exact wire facts, so the sum of two
    /// scans equals the scan of their concatenation.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        let mut variants = self.triangles.variants;
        for (sum, add) in variants.iter_mut().zip(other.triangles.variants) {
            *sum += add;
        }
        Self {
            command_count: self.command_count + other.command_count,
            wire_bytes: self.wire_bytes + other.wire_bytes,
            triangles: RawRdpTriangleCommandCounts { variants },
            rectangles: RawRdpRectangleCommandCounts {
                texture: self.rectangles.texture + other.rectangles.texture,
                texture_flipped: self.rectangles.texture_flipped + other.rectangles.texture_flipped,
                fill: self.rectangles.fill + other.rectangles.fill,
            },
            sync_sites: RawRdpSyncSiteCounts {
                load: self.sync_sites.load + other.sync_sites.load,
                pipe: self.sync_sites.pipe + other.sync_sites.pipe,
                tile: self.sync_sites.tile + other.sync_sites.tile,
                full: self.sync_sites.full + other.sync_sites.full,
            },
        }
    }

    fn record(&mut self, opcode: u8, width: usize) {
        self.command_count += 1;
        self.wire_bytes += width;
        match opcode {
            0x08..=0x0f => self.triangles.variants[usize::from(opcode & 0x07)] += 1,
            RDP_TEXRECT => self.rectangles.texture += 1,
            RDP_TEXRECTFLIP => self.rectangles.texture_flipped += 1,
            RDP_SYNC_LOAD => self.sync_sites.load += 1,
            RDP_SYNC_PIPE => self.sync_sites.pipe += 1,
            RDP_SYNC_TILE => self.sync_sites.tile += 1,
            RDP_SYNC_FULL => self.sync_sites.full += 1,
            RDP_FILL_RECTANGLE => self.rectangles.fill += 1,
            _ => {}
        }
    }
}

/// The outcome of scanning a raw-RDP command range.
///
/// A range can end in the middle of a command whose opcode width is known.
/// On hardware that is not an error: the DPC accepts END extensions in 8-byte
/// increments, so a 16-byte command straddles two END writes and CURRENT
/// simply stalls at that command's start until a later END exposes the rest.
/// `coalesce_dp_submissions` (`fn64-abi`) already documents and handles this
/// for RSP-produced streams; raw CPU MMIO ingress needs the same distinction,
/// and it could not have it while a truncated tail returned the same
/// `RenderError` as a genuinely malformed opcode.
///
/// **`Err(RenderError)` remains the third outcome and keeps its meaning.**
/// Only a KNOWN-width command overrunning the range end becomes
/// `Incomplete`; a misaligned or empty range, and an
/// address-space overflow all still reject loudly. Turning real garbage into
/// a silent stall is the one failure this type must not enable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawRdpScan<T, P> {
    /// Every command in the range was whole.
    Complete(T),
    /// The range ends inside a command. `complete_prefix` is the result
    /// accumulated from the whole commands before it.
    Incomplete {
        complete_prefix: T,
        command_start: P,
        bytes_required: u32,
        bytes_available: u32,
    },
}

impl<T, P> RawRdpScan<T, P> {
    /// The `Complete` payload, or `None` when the scan stalled.
    pub fn complete(self) -> Option<T> {
        match self {
            Self::Complete(value) => Some(value),
            Self::Incomplete { .. } => None,
        }
    }

    /// True when the range ends inside a known-width command.
    pub const fn is_incomplete(&self) -> bool {
        matches!(self, Self::Incomplete { .. })
    }

    /// Transform the accumulated result without changing completion state or
    /// incomplete-tail geometry.
    pub fn map<U>(self, map: impl FnOnce(T) -> U) -> RawRdpScan<U, P> {
        match self {
            Self::Complete(value) => RawRdpScan::Complete(map(value)),
            Self::Incomplete {
                complete_prefix,
                command_start,
                bytes_required,
                bytes_available,
            } => RawRdpScan::Incomplete {
                complete_prefix: map(complete_prefix),
                command_start,
                bytes_required,
                bytes_available,
            },
        }
    }
}

/// Inspect one exact raw DPC range for the command that generates the public
/// DP completion interrupt.
///
/// `rdram` is fn64's native-word storage representation; `start` and `end`
/// are logical guest byte offsets. The inspector uses [`fn64_runtime::RdramView`]
/// rather than treating storage bytes as a flat big-endian stream.
pub fn inspect_raw_rdp_full_sync(
    rdram: &[u8],
    start: u32,
    end: u32,
) -> Result<RawRdpScan<DpFullSyncStatus, u32>, RenderError> {
    let reject = |reason: String| RenderError::Backend {
        backend: "rdp-full-sync-inspection",
        reason,
    };
    if start >= end || !start.is_multiple_of(8) || !end.is_multiple_of(8) {
        return Err(reject(format!(
            "raw RDP range [{start:#010x}, {end:#010x}) must be nonempty and 8-byte aligned"
        )));
    }
    if end as usize > rdram.len() {
        return Err(reject(format!(
            "raw RDP range end {end:#010x} exceeds RDRAM length {:#x}",
            rdram.len()
        )));
    }

    let view = fn64_runtime::RdramView::from_storage(rdram);
    let mut reached = false;
    let mut pc = start;
    while pc < end {
        let wire_opcode = (view.read_u32(fn64_runtime::RdramAddr::from_offset(pc)) >> 24) as u8;
        // Bits 63:62 are don't-care; the command is the low six bits. Masking
        // here is what makes completion detection spelling-independent -- a
        // Sync Full emitted as 0x29, 0x69, 0xa9 or 0xe9 is the same command
        // and must all be seen, or the DP completion interrupt is missed.
        let opcode = wire_opcode & 0x3f;
        reached |= opcode == RDP_SYNC_FULL;
        let width = raw_rdp_command_width(opcode).ok_or_else(|| {
            reject(format!(
                "raw RDP opcode {opcode:#04x} (wire byte {wire_opcode:#04x}) at {pc:#010x} \
                 has no public command width"
            ))
        })?;
        pc = pc.checked_add(width).ok_or_else(|| {
            reject(format!(
                "raw RDP command at {pc:#010x} overflows address space"
            ))
        })?;
        if pc > end {
            // Known-width command overruns the range: STALL, not reject.
            // The prefix before it is whole and its completion result stands.
            let command_start = pc - width;
            return Ok(RawRdpScan::Incomplete {
                complete_prefix: if reached {
                    DpFullSyncStatus::Reached
                } else {
                    DpFullSyncStatus::NotReached
                },
                command_start,
                bytes_required: width,
                bytes_available: end - command_start,
            });
        }
    }

    Ok(RawRdpScan::Complete(if reached {
        DpFullSyncStatus::Reached
    } else {
        DpFullSyncStatus::NotReached
    }))
}

/// Count the `SYNC_FULL` sites in one owned raw-DPC command word image.
///
/// Unlike [`inspect_raw_rdp_full_sync`], which reads live RDRAM and answers a
/// yes/no question, this walks a caller-owned big-endian word image and
/// answers *how many* -- the number a producer needs in order to supply one
/// [`fn64_render_ir::FullSyncBoundary`] per decoded site, which
/// `fn64-render-ir`'s stream derivation requires exactly. It works for XBUS
/// captures too, whose words never live in RDRAM at all.
///
/// Uses the same structural stride walk and the same six-bit opcode masking
/// as the RDRAM inspector, for the same reason: a guessed stride
/// resynchronizes the scan onto payload bytes and lets a triangle
/// coefficient impersonate `G_RDPFULLSYNC`.
///
/// Nonclaim: a count is a count of decoded *sites*. It says nothing about
/// whether any DP interrupt was raised or observed for them.
pub fn count_raw_rdp_full_sync_sites(
    words: &[u32],
) -> Result<RawRdpScan<usize, usize>, RenderError> {
    inspect_raw_rdp_structural_workload_for(words, "rdp-full-sync-site-count")
        .map(|scan| scan.map(|workload| workload.sync_sites().full()))
}

/// Inspect one owned big-endian raw-DPC word image without backend state.
///
/// The walk uses [`raw_rdp_command_width`] and the same incomplete-tail shape
/// as the FullSync counter. Only whole commands contribute to
/// [`RawRdpStructuralWorkload`]; the opcode of a truncated final command is
/// enough to establish its required width, but not enough to count it as work.
pub fn inspect_raw_rdp_structural_workload(
    words: &[u32],
) -> Result<RawRdpScan<RawRdpStructuralWorkload, usize>, RenderError> {
    inspect_raw_rdp_structural_workload_for(words, "rdp-structural-workload-inspection")
}

fn inspect_raw_rdp_structural_workload_for(
    words: &[u32],
    backend: &'static str,
) -> Result<RawRdpScan<RawRdpStructuralWorkload, usize>, RenderError> {
    let reject = |reason: String| RenderError::Backend { backend, reason };
    let byte_len = std::mem::size_of_val(words);
    let mut workload = RawRdpStructuralWorkload::default();
    let mut offset = 0_usize;
    while offset < byte_len {
        let wire_opcode = (words[offset / size_of::<u32>()] >> 24) as u8;
        let opcode = wire_opcode & 0x3f;
        let width = raw_rdp_command_width(opcode).ok_or_else(|| {
            reject(format!(
                "raw RDP opcode {opcode:#04x} (wire byte {wire_opcode:#04x}) at word offset \
                 {offset:#x} has no public command width"
            ))
        })? as usize;
        offset += width;
        if offset > byte_len {
            // Known-width command overruns the image: STALL, not reject.
            let command_start = offset - width;
            return Ok(RawRdpScan::Incomplete {
                complete_prefix: workload,
                command_start,
                bytes_required: width as u32,
                bytes_available: (byte_len - command_start) as u32,
            });
        }
        workload.record(opcode, width);
    }
    Ok(RawRdpScan::Complete(workload))
}

/// N64brew, RDP Commands 0x3D and 0x3F: width[9:0] encodes pixels minus
/// one. Bits 18:10 are ignored by the RDP. Libdragon's rdpq_set_color_image_raw
/// and rdpq_set_texture_image_raw store validator height metadata there.
pub const fn raw_rdp_image_width(w0: u32) -> u16 {
    (w0 & 0x03ff) as u16 + 1
}

/// The IR scanner owns framing. All six-bit RDP commands have a width,
/// including the No Operation blocks (N64brew, RDP Commands).
/// Keep the optional result for existing callers.
pub fn raw_rdp_command_width(opcode: u8) -> Option<u32> {
    Some(fn64_render_ir::DramCommandStream::command_width(opcode))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_word(storage: &mut [u8], offset: u32, word: u32) {
        fn64_runtime::RdramViewMut::from_storage(storage)
            .write_u32(fn64_runtime::RdramAddr::from_offset(offset), word);
    }

    #[test]
    fn full_sync_is_found_only_at_command_boundaries() {
        let mut rdram = vec![0; 40];
        write_word(&mut rdram, 0, 0x0800_0000);
        write_word(&mut rdram, 8, 0xe900_0000);
        assert_eq!(
            inspect_raw_rdp_full_sync(&rdram, 0, 32).unwrap(),
            RawRdpScan::Complete(DpFullSyncStatus::NotReached)
        );
        write_word(&mut rdram, 32, 0xe900_0000);
        assert_eq!(
            inspect_raw_rdp_full_sync(&rdram, 0, 40).unwrap(),
            RawRdpScan::Complete(DpFullSyncStatus::Reached)
        );
    }

    #[test]
    fn public_variable_width_commands_match_table_11() {
        for (opcode, width) in [
            (0x08, 32),
            (0x09, 48),
            (0x0a, 96),
            (0x0b, 112),
            (0x0c, 96),
            (0x0d, 112),
            (0x0e, 160),
            (0x0f, 176),
            (0xe4, 16),
            (0xe5, 16),
        ] {
            assert_eq!(raw_rdp_command_width(opcode), Some(width));
        }
    }

    /// Every id in the low No Operation block is one 64-bit command word.
    /// Pinned individually rather than as a range so a future edit that drops
    /// one of them fails on the specific opcode.
    #[test]
    fn low_no_operation_block_is_one_command_word_each() {
        for opcode in [0x00u8, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07] {
            assert_eq!(
                raw_rdp_command_width(opcode),
                Some(8),
                "RDP No Operation {opcode:#04x} must be one 64-bit command word"
            );
        }
    }

    #[test]
    fn raw_noop_block_advances_one_word_without_a_payload_sync() {
        for prefix in [0u8, 0x40, 0x80, 0xc0] {
            for id in (0x10..=0x23).chain([0x31]) {
                let opcode = prefix | id;
                assert_eq!(raw_rdp_command_width(opcode), Some(8));
                let words = [u32::from(opcode) << 24 | 0x00ff_ffff, 0xe900_0000, 0xe900_0000, 0];
                let counts = inspect_raw_rdp_structural_workload(&words).unwrap().complete().unwrap();
                assert_eq!(counts.command_count(), 2);
                assert_eq!(counts.sync_sites().full(), 1);
            }
        }
    }

    /// Bits 63:62 are don't-care, so all four spellings of a command must
    /// resolve identically. Revenge emits `Set Color Image` as `0x7f` where
    /// the GBI macros emit `0xff`; reading the full byte accepted only the
    /// latter and aborted the run mid-frame on the former.
    #[test]
    fn command_width_ignores_the_two_dont_care_prefix_bits() {
        for command in 0x00u8..=0x3f {
            let widths: Vec<_> = [0x00u8, 0x40, 0x80, 0xc0]
                .into_iter()
                .map(|prefix| raw_rdp_command_width(prefix | command))
                .collect();
            assert!(
                widths.iter().all(|width| *width == widths[0]),
                "command {command:#04x} resolves differently per prefix: {widths:?}"
            );
        }
        assert_eq!(raw_rdp_command_width(0x7f), Some(8));
        assert_eq!(raw_rdp_command_width(0xff), Some(8));
    }

    /// Completion detection must be spelling-independent too. A Sync Full the
    /// scanner fails to recognize is a DP completion interrupt never raised.
    #[test]
    fn full_sync_is_recognized_under_every_prefix_spelling() {
        for prefix in [0x00u8, 0x40, 0x80, 0xc0] {
            let mut rdram = vec![0; 8];
            write_word(&mut rdram, 0, u32::from(prefix | RDP_SYNC_FULL) << 24);
            assert_eq!(
                inspect_raw_rdp_full_sync(&rdram, 0, 8).unwrap(),
                RawRdpScan::Complete(DpFullSyncStatus::Reached),
                "Sync Full spelled {:#04x} must be recognized",
                prefix | RDP_SYNC_FULL
            );
        }
    }

    /// A no-operation command advances by exactly one word, so a `FullSync`
    /// in the following word is still found. This is the behaviour Revenge
    /// needs: its microcode emits `0x07` mid-stream.
    #[test]
    fn low_no_operation_commands_do_not_desynchronize_the_scan() {
        for opcode in [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07] {
            let mut rdram = vec![0; 16];
            write_word(&mut rdram, 0, u32::from(opcode) << 24);
            write_word(&mut rdram, 8, 0xe900_0000);
            assert_eq!(
                inspect_raw_rdp_full_sync(&rdram, 0, 16).unwrap(),
                RawRdpScan::Complete(DpFullSyncStatus::Reached),
                "No Operation {opcode:#04x} must advance exactly one word"
            );
        }
    }

    #[test]
    fn texture_rectangle_payload_cannot_impersonate_full_sync() {
        for opcode in [0xe4u8, 0xe5] {
            let mut rdram = vec![0; 24];
            write_word(&mut rdram, 0, u32::from(opcode) << 24);
            write_word(&mut rdram, 8, 0xe900_0000);
            assert_eq!(
                inspect_raw_rdp_full_sync(&rdram, 0, 24).unwrap(),
                RawRdpScan::Complete(DpFullSyncStatus::NotReached)
            );
        }
    }

    fn structural_command(words: &mut Vec<u32>, wire_opcode: u8) {
        let width = raw_rdp_command_width(wire_opcode).expect("test opcode has a public width");
        words.push(u32::from(wire_opcode) << 24);
        words.resize(words.len() + width as usize / size_of::<u32>() - 1, 0);
    }

    #[test]
    fn structural_workload_counts_whole_commands_by_wire_family() {
        let mut words = Vec::new();
        for opcode in [
            0x00, 0x08, 0x0e, 0x0f, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x36, 0x3f,
        ] {
            structural_command(&mut words, opcode);
        }

        let RawRdpScan::Complete(workload) = inspect_raw_rdp_structural_workload(&words).unwrap()
        else {
            panic!("complete command image must produce a complete structural workload");
        };
        assert_eq!(workload.command_count(), 12);
        assert_eq!(workload.wire_bytes(), words.len() * size_of::<u32>());
        assert_eq!(workload.triangles().total(), 3);
        assert_eq!(workload.triangles().variant(false, false, false), 1);
        assert_eq!(workload.triangles().variant(true, true, false), 1);
        assert_eq!(workload.triangles().variant(true, true, true), 1);
        assert_eq!(workload.rectangles().texture(), 1);
        assert_eq!(workload.rectangles().texture_flipped(), 1);
        assert_eq!(workload.rectangles().fill(), 1);
        assert_eq!(workload.rectangles().total(), 3);
        assert_eq!(workload.sync_sites().load(), 1);
        assert_eq!(workload.sync_sites().pipe(), 1);
        assert_eq!(workload.sync_sites().tile(), 1);
        assert_eq!(workload.sync_sites().full(), 1);
        assert_eq!(workload.sync_sites().total(), 4);
    }

    #[test]
    fn structural_workload_ignores_triangle_payload_opcodes_and_wire_prefixes() {
        let mut words = Vec::new();
        structural_command(&mut words, 0xce);
        words[1] = 0xe9_00_00_00;
        words[2] = 0xe4_00_00_00;
        structural_command(&mut words, 0xa5);
        structural_command(&mut words, 0x69);

        let RawRdpScan::Complete(workload) = inspect_raw_rdp_structural_workload(&words).unwrap()
        else {
            panic!("complete command image must produce a complete structural workload");
        };
        assert_eq!(workload.command_count(), 3);
        assert_eq!(workload.triangles().variant(true, true, false), 1);
        assert_eq!(workload.rectangles().texture_flipped(), 1);
        assert_eq!(workload.sync_sites().full(), 1);
        assert_eq!(
            count_raw_rdp_full_sync_sites(&words).unwrap().complete(),
            Some(1)
        );
    }

    #[test]
    fn structural_workload_incomplete_tail_retains_only_the_whole_prefix() {
        let mut words = Vec::new();
        structural_command(&mut words, RDP_SYNC_LOAD);
        words.push(0x0e00_0000);

        assert_eq!(
            inspect_raw_rdp_structural_workload(&words).unwrap(),
            RawRdpScan::Incomplete {
                complete_prefix: RawRdpStructuralWorkload {
                    command_count: 1,
                    wire_bytes: 8,
                    triangles: RawRdpTriangleCommandCounts::default(),
                    rectangles: RawRdpRectangleCommandCounts::default(),
                    sync_sites: RawRdpSyncSiteCounts {
                        load: 1,
                        ..RawRdpSyncSiteCounts::default()
                    },
                },
                command_start: 8,
                bytes_required: 160,
                bytes_available: 4,
            }
        );
        assert_eq!(
            count_raw_rdp_full_sync_sites(&words).unwrap(),
            RawRdpScan::Incomplete {
                complete_prefix: 0,
                command_start: 8,
                bytes_required: 160,
                bytes_available: 4,
            }
        );
    }


}
