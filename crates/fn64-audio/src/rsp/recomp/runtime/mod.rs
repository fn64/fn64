//! The typed runtime substrate the recompiled Rust calls into: the scalar
//! register file, the DMA engine, and the CP2 vector load/store + scalar
//! transfer semantics that the [`crate::rsp::vu_ops`] compute layer does NOT
//! cover.
//!
//! ## Why this is type-safe
//!
//! The generated code never does a raw byte reinterpret. It calls named
//! methods here (`vload`, `vstore`, `mfc2`, `dma_read`, …) whose signatures
//! are `u32`/`i16`/`[i16; 8]`/`&mut VuState` — the byte-lane swizzle,
//! sign-extension, and element rotation live in ONE audited place, so the
//! whole class of "reinterpret a `u8*` at the wrong offset" bug that plagues
//! C recomp cannot appear in the emitter's output.
//!
//! ## Provenance
//!
//! The vector load/store element semantics follow the public SGI *Nintendo 64
//! RSP Programmer's Guide*, Chapter 3 and instruction appendix: a
//! quad load (`LQV`) fills the vector from the addressed 16-byte-aligned
//! window; `LDV`/`LLV`/`LSV`/`LBV` fill 8/4/2/1 bytes starting at element
//! `e`; the packed loads (`LPV`/`LUV`/`LHV`/`LFV`) spread bytes across lanes
//! with a shift. No GPL `rsp_vu_impl.hpp` was read. The DMA engine mirrors
//! `rsp_recomp.cpp`'s `SET_DMA_*`/`DO_DMA_*` macro contract (copy between a
//! DRAM window in `rdram` and the RSP DMEM, byte-for-byte).

use crate::rsp::context::{RspContext, RspExitReason};
use crate::rsp::decode::{VLoadOp, VStoreOp};
use crate::rsp::dmem::{Dmem, DMEM_SIZE};
use crate::rsp::vu::{Vec8, VuState, LANES};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

static DMA_TRACE_SEQ: AtomicU64 = AtomicU64::new(0);

/// One diagnostic observation of an SP DMA command at its execution point.
///
/// This journal is intentionally absent from [`RspArchitecturalState`] and
/// [`RspMachineState`]. It can characterize a microcode as a black box, but
/// cannot influence execution, comparison, or commit authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RspDmaJournalEntry {
    pub direction: RspDmaDirection,
    pub effective_dram_address: u32,
    pub sp_mem_address: u32,
    pub raw_length_descriptor: u32,
}

/// An SP DMA that touched RDRAM addresses past the supplied backing (the
/// installed RDRAM). The transfer completed as hardware does: reads returned
/// zero and writes were discarded. Callers drain these to count them, since
/// `dma_journal` carries the populated part only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RspUnpopulatedDma {
    pub direction: RspDmaDirection,
    pub first_dram_address: u32,
    pub bytes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RspDmaDirection {
    Read,
    Write,
}

/// Maximum sparse temporal RDRAM payload retained by one RSP task.
pub const MAX_TEMPORAL_BEFORE_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of SP DMA rows retained by one RSP task's temporal log.
pub const MAX_TEMPORAL_BEFORE_IMAGES: usize = 1_048_576;

/// One RDRAM version observed when the RSP submitted a DPC command range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RspRdramReadEpoch(NonZeroU64);

impl RspRdramReadEpoch {
    const INITIAL: Self = Self(NonZeroU64::MIN);

    pub const fn get(self) -> u64 {
        self.0.get()
    }

    fn checked_next(self) -> Self {
        let value = self
            .get()
            .checked_add(1)
            .expect("RSP temporal RDRAM epoch overflow before SP DMA mutation");
        Self(NonZeroU64::new(value).expect("a nonzero epoch successor remains nonzero"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RspRdramStorageIdentity {
    address: usize,
    byte_len: usize,
}

impl RspRdramStorageIdentity {
    fn of(storage: &[u8]) -> Self {
        Self {
            address: storage.as_ptr() as usize,
            byte_len: storage.len(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RspRdramBeforeImage {
    after_epoch: RspRdramReadEpoch,
    start: usize,
    bytes: Range<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BeforeImages {
    rows: Vec<RspRdramBeforeImage>,
    bytes: Vec<u8>,
}

// Only empty storage can return to the pool. A drained history or a
// snapshot can outlive the machine and must keep its own rows and bytes.
thread_local! {
    static BEFORE_IMAGE_STORAGE: std::cell::Cell<(Vec<RspRdramBeforeImage>, Vec<u8>)> =
        const { std::cell::Cell::new((Vec::new(), Vec::new())) };
}

impl BeforeImages {
    const MAX_CACHED_BYTES: usize = 2 * 1024 * 1024;

    fn len(&self) -> usize {
        self.rows.len()
    }

    fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn record(
        &mut self,
        after_epoch: RspRdramReadEpoch,
        start: usize,
        source: &[u8],
    ) -> Result<(), TemporalHistoryCapacityError> {
        let next_bytes =
            checked_temporal_history_growth(self.len(), self.bytes.len(), source.len())?;
        if self.rows.capacity() == 0 {
            (self.rows, self.bytes) = BEFORE_IMAGE_STORAGE.take();
        }
        let bytes = self.bytes.len()..next_bytes;
        self.bytes.extend_from_slice(source);
        self.rows.push(RspRdramBeforeImage {
            after_epoch,
            start,
            bytes,
        });
        Ok(())
    }
}

impl Drop for BeforeImages {
    fn drop(&mut self) {
        if self.rows.capacity() == 0
            || self.bytes.capacity() + self.rows.capacity() * size_of::<RspRdramBeforeImage>()
                > Self::MAX_CACHED_BYTES
        {
            return;
        }
        self.rows.clear();
        self.bytes.clear();
        let _ = BEFORE_IMAGE_STORAGE.try_with(|slot| {
            slot.set((
                std::mem::take(&mut self.rows),
                std::mem::take(&mut self.bytes),
            ));
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RspRdramHistoryError {
    StorageIdentityMismatch {
        expected_address: usize,
        expected_byte_len: usize,
        actual_address: usize,
        actual_byte_len: usize,
    },
    EpochAfterHistory {
        requested: RspRdramReadEpoch,
        current: RspRdramReadEpoch,
    },
    RangeOverflow {
        start: usize,
        byte_len: usize,
    },
    RangeOutsideStorage {
        start: usize,
        end: usize,
        storage_len: usize,
    },
}

/// Move-only authority pairing captured DPC commands with the sparse RDRAM
/// before-images needed to read memory at each submission's epoch.
#[derive(Debug, PartialEq, Eq)]
pub struct RspDeferredDpcHistory {
    submissions: Vec<RspDpSubmission>,
    storage_identity: RspRdramStorageIdentity,
    current_epoch: RspRdramReadEpoch,
    before_images: BeforeImages,
}

impl RspDeferredDpcHistory {
    pub fn submissions(&self) -> &[RspDpSubmission] {
        &self.submissions
    }

    /// Drain commands while retaining this authority for their deferred source reads.
    pub fn take_submissions(&mut self) -> Vec<RspDpSubmission> {
        std::mem::take(&mut self.submissions)
    }

    pub const fn current_epoch(&self) -> RspRdramReadEpoch {
        self.current_epoch
    }

    pub fn before_image_count(&self) -> usize {
        self.before_images.len()
    }

    pub const fn before_image_byte_len(&self) -> usize {
        self.before_images.bytes.len()
    }

    /// Returns true if any recorded RDRAM write after `epoch` overlaps `[start, end)`.
    pub fn has_writes_after(&self, epoch: RspRdramReadEpoch, start: usize, end: usize) -> bool {
        // `before_images` is appended in strictly increasing `after_epoch` order
        // by `write_rsp_memory_to_rdram`, so reverse iteration stops as soon as
        // `after_epoch <= epoch`.
        for image in self.before_images.rows.iter().rev() {
            if image.after_epoch <= epoch {
                break;
            }
            let image_end = image
                .start
                .checked_add(image.bytes.len())
                .expect("validated temporal before-image range overflowed later");
            if start.max(image.start) < end.min(image_end) {
                return true;
            }
        }
        false
    }

    /// Copy raw backing bytes as they existed at `epoch`.
    pub fn copy_storage_at(
        &self,
        epoch: RspRdramReadEpoch,
        final_storage: &[u8],
        start: usize,
        out: &mut [u8],
    ) -> Result<(), RspRdramHistoryError> {
        let actual_identity = RspRdramStorageIdentity::of(final_storage);
        if actual_identity != self.storage_identity {
            return Err(RspRdramHistoryError::StorageIdentityMismatch {
                expected_address: self.storage_identity.address,
                expected_byte_len: self.storage_identity.byte_len,
                actual_address: actual_identity.address,
                actual_byte_len: actual_identity.byte_len,
            });
        }
        if epoch > self.current_epoch {
            return Err(RspRdramHistoryError::EpochAfterHistory {
                requested: epoch,
                current: self.current_epoch,
            });
        }
        let end = start
            .checked_add(out.len())
            .ok_or(RspRdramHistoryError::RangeOverflow {
                start,
                byte_len: out.len(),
            })?;
        let source =
            final_storage
                .get(start..end)
                .ok_or(RspRdramHistoryError::RangeOutsideStorage {
                    start,
                    end,
                    storage_len: final_storage.len(),
                })?;
        out.copy_from_slice(source);
        for image in self.before_images.rows.iter().rev() {
            if image.after_epoch <= epoch {
                break;
            }
            let image_end = image
                .start
                .checked_add(image.bytes.len())
                .expect("validated temporal before-image range overflowed later");
            let overlap_start = start.max(image.start);
            let overlap_end = end.min(image_end);
            if overlap_start >= overlap_end {
                continue;
            }
            let output_offset = overlap_start - start;
            let image_offset = image.bytes.start + (overlap_start - image.start);
            let len = overlap_end - overlap_start;
            out[output_offset..output_offset + len]
                .copy_from_slice(&self.before_images.bytes[image_offset..image_offset + len]);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TemporalHistoryCapacityError {
    EntryLimit {
        current: usize,
        added: usize,
        limit: usize,
    },
    ByteLimit {
        current: usize,
        added: usize,
        limit: usize,
    },
}

fn checked_temporal_history_growth(
    current_entries: usize,
    current_bytes: usize,
    added_bytes: usize,
) -> Result<usize, TemporalHistoryCapacityError> {
    let added_entries = 1usize;
    let next_entries = current_entries.checked_add(added_entries).ok_or(
        TemporalHistoryCapacityError::EntryLimit {
            current: current_entries,
            added: added_entries,
            limit: MAX_TEMPORAL_BEFORE_IMAGES,
        },
    )?;
    if next_entries > MAX_TEMPORAL_BEFORE_IMAGES {
        return Err(TemporalHistoryCapacityError::EntryLimit {
            current: current_entries,
            added: added_entries,
            limit: MAX_TEMPORAL_BEFORE_IMAGES,
        });
    }
    let next_bytes =
        current_bytes
            .checked_add(added_bytes)
            .ok_or(TemporalHistoryCapacityError::ByteLimit {
                current: current_bytes,
                added: added_bytes,
                limit: MAX_TEMPORAL_BEFORE_IMAGE_BYTES,
            })?;
    if next_bytes > MAX_TEMPORAL_BEFORE_IMAGE_BYTES {
        return Err(TemporalHistoryCapacityError::ByteLimit {
            current: current_bytes,
            added: added_bytes,
            limit: MAX_TEMPORAL_BEFORE_IMAGE_BYTES,
        });
    }
    Ok(next_bytes)
}

/// The one owned representation of an RDP command-DMA range.
///
/// XBUS retains logical DMEM bytes because the ucode can reuse its small
/// command ring before deferred rendering. RDRAM retains canonical command
/// words captured at CMD_END. The variants make it impossible to retain two
/// independently mutable copies of the same command stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RspDpCommandSource {
    RdramWords(Vec<u32>),
    XbusBytes(Vec<u8>),
}

/// Diagnostic task-relative instruction step at which one `DP_END` executed.
///
/// This is not an RSP cycle count. It follows the execution lane's existing
/// diagnostic step accounting, including its current treatment of delay slots,
/// and therefore carries no guest-visible timing authority by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RspDpEndStep(u64);

impl RspDpEndStep {
    pub const fn new(step: u64) -> Self {
        Self(step)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// One RDP command-DMA range submitted through the RSP's DPC CP0 registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RspDpSubmission {
    pub start: u32,
    pub end: u32,
    source: RspDpCommandSource,
    read_epoch: RspRdramReadEpoch,
    dp_end_step: Option<RspDpEndStep>,
    release_cycle: u64,
}

impl RspDpSubmission {
    pub fn from_rdram_words(start: u32, end: u32, words: Vec<u32>) -> Self {
        let byte_len = Self::validated_byte_len("RDRAM", start, end);
        let expected = byte_len / core::mem::size_of::<u32>();
        assert_eq!(
            words.len(),
            expected,
            "RSP RDRAM DPC range [{start:#010x}, {end:#010x}) requires {expected} words"
        );
        Self {
            start,
            end,
            source: RspDpCommandSource::RdramWords(words),
            read_epoch: RspRdramReadEpoch::INITIAL,
            dp_end_step: None,
            release_cycle: 0,
        }
    }

    pub fn from_xbus_bytes(start: u32, end: u32, bytes: Vec<u8>) -> Self {
        let expected = Self::validated_byte_len("XBUS", start, end);
        assert_eq!(
            bytes.len(),
            expected,
            "RSP XBUS DPC range [{start:#010x}, {end:#010x}) requires {expected} bytes"
        );
        Self {
            start,
            end,
            source: RspDpCommandSource::XbusBytes(bytes),
            read_epoch: RspRdramReadEpoch::INITIAL,
            dp_end_step: None,
            release_cycle: 0,
        }
    }

    pub const fn is_xbus(&self) -> bool {
        matches!(self.source, RspDpCommandSource::XbusBytes(_))
    }

    pub const fn source(&self) -> &RspDpCommandSource {
        &self.source
    }

    pub const fn read_epoch(&self) -> RspRdramReadEpoch {
        self.read_epoch
    }

    /// End of the issuing instruction relative to this dispatch, in RCP clocks.
    pub const fn release_cycle(&self) -> u64 {
        self.release_cycle
    }

    /// Diagnostic instruction count, absent on synthetic submissions.
    pub const fn dp_end_step(&self) -> Option<RspDpEndStep> {
        self.dp_end_step
    }

    fn captured_at(mut self, read_epoch: RspRdramReadEpoch) -> Self {
        self.read_epoch = read_epoch;
        self
    }

    fn ended_at_step(mut self, step: RspDpEndStep) -> Self {
        self.dp_end_step = Some(step);
        self
    }

    pub fn into_parts(self) -> (u32, u32, RspDpCommandSource) {
        (self.start, self.end, self.source)
    }

    fn validated_byte_len(source: &str, start: u32, end: u32) -> usize {
        assert!(
            start < end && start.is_multiple_of(8) && end.is_multiple_of(8),
            "RSP {source} DPC range [{start:#010x}, {end:#010x}) must be ordered and 8-byte aligned"
        );
        (end - start) as usize
    }
}

/// The logical IMEM byte range replaced by one pending SP read-DMA.
///
/// RSP DMA wraps within the 4 KiB memory bank, so membership is expressed as
/// circular distance rather than a non-wrapping host range. The descriptor's
/// rectangular lines are contiguous on the RSP-memory side; DRAM `skip`
/// changes only the source stride. This follows the public SGI *Nintendo 64
/// RSP Programmer's Guide*, DMA engine length/count/skip register semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImemDmaSpan {
    start: usize,
    byte_len: usize,
}

/// Pointer-free RSP architectural state carried across an HLE/LLE boundary.
///
/// DMEM, IMEM, and RDRAM remain in their typed owners. This value owns every
/// future-visible non-memory register and queued DPC submission, but excludes
/// the interpreter's diagnostic instruction counter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RspArchitecturalState {
    gprs: [u32; 32],
    dma_dram_address: u32,
    dma_mem_address: u32,
    dma_current_dram_address: u32,
    dma_current_mem_address: u32,
    dma_current_length: u32,
    jump_target: u32,
    resume_address: u32,
    resume_delay: bool,
    vu: VuState,
    sp_status: u32,
    sp_semaphore: bool,
    dma_read_length: u32,
    dma_write_length: u32,
    dp_start: u32,
    dp_end: u32,
    dp_current: u32,
    dp_status: u32,
    dp_clock: u32,
    dp_busy: u32,
    dp_pipe_busy: u32,
    dp_tmem_busy: u32,
    dp_submissions: Vec<RspDpSubmission>,
    rdram_storage_identity: Option<RspRdramStorageIdentity>,
    rdram_read_epoch: RspRdramReadEpoch,
    rdram_before_images: BeforeImages,
}

/// Used only for equality within a watched slice, never as a continuation.
#[derive(PartialEq, Eq)]
pub(crate) struct PollSnapshot {
    registers: RspArchitecturalState,
    submissions: usize,
    before_image_bytes: usize,
    last_release: Option<u64>,
}

impl PollSnapshot {
    pub(crate) fn waiting_for_unfreeze(&self) -> bool {
        self.registers.dp_status & fn64_runtime::DPC_STATUS_FREEZE != 0 && self.submissions == 0
    }
}

impl RspArchitecturalState {
    pub const fn gprs(&self) -> &[u32; 32] {
        &self.gprs
    }

    /// The pending `SP_DRAM_ADDR` latch, which the next length write uses.
    pub const fn dma_dram_address(&self) -> u32 {
        self.dma_dram_address
    }

    /// The pending `SP_MEM_ADDR` latch, which the next length write uses.
    pub const fn dma_mem_address(&self) -> u32 {
        self.dma_mem_address
    }

    /// The `SP_DRAM_ADDR` readback value.
    pub const fn dma_current_dram_address(&self) -> u32 {
        self.dma_current_dram_address
    }

    /// The `SP_MEM_ADDR` readback value.
    pub const fn dma_current_mem_address(&self) -> u32 {
        self.dma_current_mem_address
    }

    /// The `SP_RD_LEN` and `SP_WR_LEN` readback value.
    pub const fn dma_current_length(&self) -> u32 {
        self.dma_current_length
    }

    pub const fn jump_target(&self) -> u32 {
        self.jump_target
    }

    pub const fn resume_address(&self) -> u32 {
        self.resume_address
    }

    pub const fn resume_delay(&self) -> bool {
        self.resume_delay
    }

    pub const fn vu(&self) -> &VuState {
        &self.vu
    }

    pub const fn sp_status(&self) -> u32 {
        self.sp_status
    }

    pub const fn sp_semaphore(&self) -> bool {
        self.sp_semaphore
    }

    pub const fn dma_read_length(&self) -> u32 {
        self.dma_read_length
    }

    pub const fn dma_write_length(&self) -> u32 {
        self.dma_write_length
    }

    pub const fn dp_start(&self) -> u32 {
        self.dp_start
    }

    pub const fn dp_end(&self) -> u32 {
        self.dp_end
    }

    pub const fn dp_current(&self) -> u32 {
        self.dp_current
    }

    pub const fn dp_status(&self) -> u32 {
        self.dp_status
    }

    pub const fn dp_clock(&self) -> u32 {
        self.dp_clock
    }

    pub const fn dp_busy(&self) -> u32 {
        self.dp_busy
    }

    pub const fn dp_pipe_busy(&self) -> u32 {
        self.dp_pipe_busy
    }

    pub const fn dp_tmem_busy(&self) -> u32 {
        self.dp_tmem_busy
    }

    pub fn dp_submissions(&self) -> &[RspDpSubmission] {
        &self.dp_submissions
    }

    /// Refresh fabric-owned transaction and pipeline flags in the RSP snapshot.
    pub fn sync_dpc_transaction_status(&mut self, live_dpc_status: u32) {
        fn64_runtime::device::sync_dpc_transaction_status(&mut self.dp_status, live_dpc_status);
    }
}

fn64_runtime::state_struct!(RspRdramReadEpoch { 0 });

fn64_runtime::state_owner! {
    /// The registers of an RSP with no DPC submission in flight. Submissions
    /// and their RDRAM before-images are bound to live storage, so
    /// [`RspArchitecturalState::save_registers`] refuses while any exist.
    pub struct RspSavedRegisters for [] RspArchitecturalState {
        saved {
            gprs: [u32; 32],
            dma_dram_address: u32,
            dma_mem_address: u32,
            dma_current_dram_address: u32,
            dma_current_mem_address: u32,
            dma_current_length: u32,
            jump_target: u32,
            resume_address: u32,
            resume_delay: bool,
            vu: VuState,
            sp_status: u32,
            sp_semaphore: bool,
            dma_read_length: u32,
            dma_write_length: u32,
            dp_start: u32,
            dp_end: u32,
            dp_current: u32,
            dp_status: u32,
            dp_clock: u32,
            dp_busy: u32,
            dp_pipe_busy: u32,
            dp_tmem_busy: u32,
            rdram_read_epoch: RspRdramReadEpoch,
        }
        kept {
            dp_submissions,
            rdram_storage_identity,
            rdram_before_images,
        }
    }
}

/// Pure, allocation-free check of whether an RSP architectural image satisfies
/// the R3 Q-SP quiet-image requirements (no DPC submissions, no before-images,
/// `resume_address == 0`, no branch-delay continuation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RspQuietImageCheck {
    pub has_dp_submissions: bool,
    pub has_rdram_before_images: bool,
    pub resume_address: u32,
    pub resume_delay: bool,
}

impl RspQuietImageCheck {
    pub const fn is_quiet(&self) -> bool {
        !self.has_dp_submissions
            && !self.has_rdram_before_images
            && self.resume_address == 0
            && !self.resume_delay
    }
}

impl RspArchitecturalState {
    pub fn quiet_image_check(&self) -> RspQuietImageCheck {
        RspQuietImageCheck {
            has_dp_submissions: !self.dp_submissions.is_empty(),
            has_rdram_before_images: !self.rdram_before_images.is_empty(),
            resume_address: self.resume_address,
            resume_delay: self.resume_delay,
        }
    }

    pub fn save_registers(&self) -> Option<RspSavedRegisters> {
        (self.dp_submissions.is_empty() && self.rdram_before_images.is_empty())
            .then(|| RspSavedRegisters::capture(self))
    }

    pub fn from_saved_registers(saved: RspSavedRegisters) -> Self {
        let mut state = RspMachine::new(&mut []).snapshot_architectural_state();
        saved.apply(&mut state);
        state
    }
}

/// Complete non-memory interpreter state. Architectural state is kept as an
/// owned value so an HLE implementation can transfer it without inheriting
/// the diagnostic instruction count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RspMachineState {
    architectural: RspArchitecturalState,
    diagnostic_steps: u64,
}

/// Pointer-free wire projection used only by private pre-rspboot captures.
/// Fields which must be empty at that boundary remain explicit so a future
/// format cannot silently reinterpret a different execution phase as entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RspMachineCaptureV1 {
    pub(crate) gprs: Vec<u32>,
    pub(crate) dma_dram_address: u32,
    pub(crate) dma_mem_address: u32,
    /// Present only when it differs from the latch. Captures written before
    /// the pending/current split have no field and mean "equal".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dma_current_dram_address: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dma_current_mem_address: Option<u32>,
    /// Present only when it is not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dma_current_length: Option<u32>,
    pub(crate) jump_target: u32,
    pub(crate) resume_address: u32,
    pub(crate) resume_delay: bool,
    pub(crate) vu_register_lanes: Vec<i16>,
    pub(crate) accumulator_lanes: Vec<i64>,
    pub(crate) vco: u16,
    pub(crate) vcc: u16,
    pub(crate) vce: u8,
    pub(crate) div_in: u16,
    pub(crate) div_in_loaded: bool,
    pub(crate) div_out: u16,
    pub(crate) sp_status: u32,
    pub(crate) sp_semaphore: bool,
    pub(crate) dma_read_length: u32,
    pub(crate) dma_write_length: u32,
    pub(crate) dp_start: u32,
    pub(crate) dp_end: u32,
    pub(crate) dp_current: u32,
    pub(crate) dp_status: u32,
    pub(crate) dp_clock: u32,
    pub(crate) dp_busy: u32,
    pub(crate) dp_pipe_busy: u32,
    pub(crate) dp_tmem_busy: u32,
    pub(crate) pending_dpc_submission_count: usize,
    pub(crate) rdram_read_epoch: u64,
    pub(crate) temporal_storage_identity_present: bool,
    pub(crate) temporal_before_image_count: usize,
    pub(crate) temporal_before_image_bytes: usize,
    pub(crate) diagnostic_steps: u64,
    pub(crate) pending_dma_journal_count: usize,
}

impl RspMachineState {
    pub(crate) fn to_capture_v1(&self) -> Result<RspMachineCaptureV1, &'static str> {
        let state = &self.architectural;
        if !state.dp_submissions.is_empty() {
            return Err("pre-rspboot capture has pending DPC submissions");
        }
        if state.rdram_storage_identity.is_some() || !state.rdram_before_images.is_empty() {
            return Err("pre-rspboot capture has pointer-bound temporal RDRAM history");
        }
        let vu = &state.vu;
        Ok(RspMachineCaptureV1 {
            gprs: state.gprs.to_vec(),
            dma_dram_address: state.dma_dram_address,
            dma_mem_address: state.dma_mem_address,
            dma_current_dram_address: (state.dma_current_dram_address != state.dma_dram_address)
                .then_some(state.dma_current_dram_address),
            dma_current_mem_address: (state.dma_current_mem_address != state.dma_mem_address)
                .then_some(state.dma_current_mem_address),
            dma_current_length: (state.dma_current_length != 0).then_some(state.dma_current_length),
            jump_target: state.jump_target,
            resume_address: state.resume_address,
            resume_delay: state.resume_delay,
            vu_register_lanes: vu.regs.r.iter().flatten().copied().collect(),
            accumulator_lanes: (0..LANES).map(|lane| vu.acc.signed(lane)).collect(),
            vco: vu.flags.vco,
            vcc: vu.flags.vcc,
            vce: vu.flags.vce,
            div_in: vu.div_in,
            div_in_loaded: vu.div_in_loaded,
            div_out: vu.div_out,
            sp_status: state.sp_status,
            sp_semaphore: state.sp_semaphore,
            dma_read_length: state.dma_read_length,
            dma_write_length: state.dma_write_length,
            dp_start: state.dp_start,
            dp_end: state.dp_end,
            dp_current: state.dp_current,
            dp_status: state.dp_status,
            dp_clock: state.dp_clock,
            dp_busy: state.dp_busy,
            dp_pipe_busy: state.dp_pipe_busy,
            dp_tmem_busy: state.dp_tmem_busy,
            pending_dpc_submission_count: 0,
            rdram_read_epoch: state.rdram_read_epoch.get(),
            temporal_storage_identity_present: false,
            temporal_before_image_count: 0,
            temporal_before_image_bytes: 0,
            diagnostic_steps: self.diagnostic_steps,
            pending_dma_journal_count: 0,
        })
    }

    pub(crate) fn from_capture_v1(wire: RspMachineCaptureV1) -> Result<Self, &'static str> {
        if wire.gprs.len() != 32 {
            return Err("captured RSP GPR bank is not exactly 32 words");
        }
        if wire.vu_register_lanes.len() != 32 * LANES {
            return Err("captured RSP VU register bank is not exactly 256 lanes");
        }
        if wire.accumulator_lanes.len() != LANES {
            return Err("captured RSP accumulator is not exactly 8 lanes");
        }
        if wire.pending_dpc_submission_count != 0
            || wire.temporal_storage_identity_present
            || wire.temporal_before_image_count != 0
            || wire.temporal_before_image_bytes != 0
            || wire.pending_dma_journal_count != 0
        {
            return Err("captured pre-rspboot state contains non-entry journals or submissions");
        }
        let read_epoch = NonZeroU64::new(wire.rdram_read_epoch)
            .ok_or("captured RSP RDRAM read epoch is zero")?;
        let mut vu = VuState::new();
        for (target, source) in vu.regs.r.iter_mut().flatten().zip(wire.vu_register_lanes) {
            *target = source;
        }
        for (lane, value) in wire.accumulator_lanes.into_iter().enumerate() {
            if !(-(1i64 << 47)..(1i64 << 47)).contains(&value) {
                return Err("captured RSP accumulator lane is outside signed 48-bit range");
            }
            vu.acc.set(lane, value);
        }
        vu.flags.vco = wire.vco;
        vu.flags.vcc = wire.vcc;
        vu.flags.vce = wire.vce;
        vu.div_in = wire.div_in;
        vu.div_in_loaded = wire.div_in_loaded;
        vu.div_out = wire.div_out;
        Ok(Self {
            architectural: RspArchitecturalState {
                gprs: wire.gprs.try_into().expect("validated 32-word GPR bank"),
                dma_dram_address: wire.dma_dram_address,
                dma_mem_address: wire.dma_mem_address,
                dma_current_dram_address: wire
                    .dma_current_dram_address
                    .unwrap_or(wire.dma_dram_address),
                dma_current_mem_address: wire
                    .dma_current_mem_address
                    .unwrap_or(wire.dma_mem_address),
                dma_current_length: wire.dma_current_length.unwrap_or(0),
                jump_target: wire.jump_target,
                resume_address: wire.resume_address,
                resume_delay: wire.resume_delay,
                vu,
                sp_status: wire.sp_status,
                sp_semaphore: wire.sp_semaphore,
                dma_read_length: wire.dma_read_length,
                dma_write_length: wire.dma_write_length,
                dp_start: wire.dp_start,
                dp_end: wire.dp_end,
                dp_current: wire.dp_current,
                dp_status: wire.dp_status,
                dp_clock: wire.dp_clock,
                dp_busy: wire.dp_busy,
                dp_pipe_busy: wire.dp_pipe_busy,
                dp_tmem_busy: wire.dp_tmem_busy,
                dp_submissions: Vec::new(),
                rdram_storage_identity: None,
                rdram_read_epoch: RspRdramReadEpoch(read_epoch),
                rdram_before_images: BeforeImages::default(),
            },
            diagnostic_steps: wire.diagnostic_steps,
        })
    }

    /// Wrap architectural state for APIs that traffic in complete machine
    /// snapshots. The new diagnostic counter starts at zero.
    pub fn from_architectural_state(architectural: RspArchitecturalState) -> Self {
        Self {
            architectural,
            diagnostic_steps: 0,
        }
    }

    pub const fn architectural_state(&self) -> &RspArchitecturalState {
        &self.architectural
    }

    pub fn into_architectural_state(self) -> RspArchitecturalState {
        self.architectural
    }

    pub const fn diagnostic_steps(&self) -> u64 {
        self.diagnostic_steps
    }

    /// Leave `passes` passes of a counted wait behind without running them.
    pub fn skip_passes(&mut self, wait: &crate::rsp::interpreter::RspCountedWait, passes: u64) {
        let counter = &mut self.architectural.gprs[usize::from(wait.counter)];
        *counter = counter.wrapping_add((wait.delta as u32).wrapping_mul(passes as u32));
        self.diagnostic_steps = self.diagnostic_steps.saturating_add(passes * wait.pass_steps);
    }

    /// Refresh fabric-owned transaction and pipeline flags in the RSP snapshot.
    pub fn sync_dpc_transaction_status(&mut self, live_dpc_status: u32) {
        self.architectural
            .sync_dpc_transaction_status(live_dpc_status);
    }

    /// Convert an rspboot-to-ucode handoff into the bounded state retained
    /// after an optimized HLE backend reports success.
    ///
    /// The backend does not expose the ucode's post-execution scalar/VU
    /// image, so this preserves rspboot-entry registers while consuming the
    /// overlay resume latch that only the represented ucode phase could use.
    /// Callers must label this as compatibility evidence, never as exact LLE
    /// post-task state.
    pub fn into_hle_compatibility_architectural_state(mut self) -> RspArchitecturalState {
        self.architectural.resume_address = 0;
        self.architectural.resume_delay = false;
        self.architectural
    }
}

impl ImemDmaSpan {
    /// Whether `pc` selects an instruction byte replaced by this DMA.
    pub fn contains_pc(self, pc: u32) -> bool {
        let offset = pc as usize & (DMEM_SIZE - 1);
        let distance = offset.wrapping_sub(self.start) & (DMEM_SIZE - 1);
        distance < self.byte_len.min(DMEM_SIZE)
    }
}

/// The full RSP machine state the recompiled ucode runs against: scalar regs
/// + DMA context (in [`RspContext`]), the 4 KiB DMEM, and the VU state.
///
/// `rdram` is borrowed for the lifetime of a single ucode run so the DMA
/// engine can move bytes between main memory and DMEM. It is `&mut [u8]`
/// Direction of an RSP SP DMA access to physical RDRAM, delivered to
/// [`RspRdramCoherenceHook`] immediately before the transfer touches RDRAM.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RspDmaAccessKind {
    ReadFromRdram,
    WriteToRdram,
}

/// Validated half-open physical RDRAM byte span `[start, end)` touched by one
/// RSP SP DMA transfer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RspRdramDmaSpan {
    start: usize,
    end: usize,
}

impl RspRdramDmaSpan {
    pub(crate) fn from_transfer(dram: usize, line_len: usize, lines: usize, skip: usize) -> Self {
        let total = if lines == 0 {
            0
        } else {
            lines
                .saturating_sub(1)
                .checked_mul(line_len.checked_add(skip).expect("RSP DMA stride overflow"))
                .and_then(|s| s.checked_add(line_len))
                .expect("RSP DMA span length overflow")
        };
        let end = dram.checked_add(total).expect("RSP DMA end overflow");
        Self { start: dram, end }
    }

    pub const fn start(self) -> usize {
        self.start
    }

    pub const fn end(self) -> usize {
        self.end
    }
}

/// Coherence hook invoked immediately before RSP SP DMA reads from or writes
/// to physical RDRAM (e.g., to lazily flush and invalidate GPU-resident
/// deferred render targets before an RSP task reads or partially overwrites
/// them).
pub trait RspRdramCoherenceHook {
    fn before_dma(&mut self, access: RspDmaAccessKind, span: RspRdramDmaSpan, rdram: &mut [u8]);
}

/// Side effect of RSP `MTC0 c4` (`SP_STATUS`) bits 3 (`SP_CLR_INTR`) and 4
/// (`SP_SET_INTR`) on `MI_INTR.SP`, recorded across an interpreter slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RspSpInterruptEffect {
    Clear,
    Set,
}

/// (a checked slice) — never a raw pointer inside this type — so every DMA
/// access is bounds-checked.
pub struct RspMachine<'a> {
    /// Scalar regs, DMA addresses, jump/resume, and the VU state.
    pub ctx: RspContext,
    /// Issue timing of everything this machine has executed (not part of
    /// the architectural state; a restored machine starts a fresh count).
    pub(crate) pipeline: crate::rsp::pipeline::RspPipeline,
    signal_writes: Option<Vec<fn64_runtime::device::SpSignalWrite>>,
    pending_signal: Option<u32>,
    pending_release: bool,
    loader_cycles: u64,
    /// Whether the program wrote DPC_START since the last drain. Excluded
    /// from the architectural state: it records an access, not a register.
    dp_start_written: bool,
    /// Whether the program wrote DPC_START after the most recent DPC command
    /// fetch in this drain window. Distinguishes a trailing `DP_START` write
    /// (even to the previous `DP_END`) from an earlier stream base.
    dp_start_written_after_last_fetch: bool,
    /// Whether the program read `SP_STATUS` since the last drain. Excluded from
    /// the architectural state for the same reason.
    sampled_sp_status: bool,
    sp_interrupt_effect: Option<RspSpInterruptEffect>,
    /// The 4 KiB data memory the compute ops read/write.
    pub dmem: Dmem,
    /// Main memory (rdram), for DMA. Bounds-checked on every access.
    pub rdram: &'a mut [u8],
    /// Explicit RDRAM/host-alias ranges admitted to the SP DMA engine. The
    /// empty default admits the supplied slice. Explicit restrictions
    /// must always contain at least one range.
    dma_rdram_ranges: Vec<Range<usize>>,
    /// RSP status bits as observed through CP0 $c4. DMA is synchronous in the
    /// recompiled runtime, so BUSY/FULL never remain set across instructions.
    sp_status: u32,
    sp_semaphore: bool,
    dma_read_length: u32,
    dma_write_length: u32,
    dp_start: u32,
    dp_end: u32,
    dp_current: u32,
    dp_status: u32,
    dp_clock: u32,
    dp_busy: u32,
    dp_pipe_busy: u32,
    dp_tmem_busy: u32,
    dp_submissions: Vec<RspDpSubmission>,
    rdram_storage_identity: RspRdramStorageIdentity,
    rdram_read_epoch: RspRdramReadEpoch,
    rdram_before_images: BeforeImages,
    /// Half-open RDRAM byte ranges written by SP DMA since the previous
    /// drain. The admitted-range check above the copy remains authoritative;
    /// this log lets callers commit only bytes the RSP could have changed.
    rdram_writes: Vec<(usize, usize)>,
    dma_journal: Vec<RspDmaJournalEntry>,
    unpopulated_dma: Vec<RspUnpopulatedDma>,
    xbus_ranges_longer_than_dmem: u32,
    rdram_coherence_hook: Option<Box<dyn RspRdramCoherenceHook + 'a>>,
}

impl<'a> RspMachine<'a> {
    /// A fresh machine bound to `rdram`, with the standard RSP boot state
    /// (`r1 = 0xFC0`, the initial stack pointer the recompiler seeds —
    /// `rsp_recomp.cpp` `r1 = 0xFC0;`).
    pub fn new(rdram: &'a mut [u8]) -> Self {
        let rdram_storage_identity = RspRdramStorageIdentity::of(rdram);
        let mut ctx = RspContext::new();
        ctx.r[1] = 0xFC0;
        RspMachine {
            ctx,
            pipeline: crate::rsp::pipeline::RspPipeline::default(),
            signal_writes: None,
            pending_signal: None,
            pending_release: false,
            loader_cycles: 0,
            dp_start_written: false,
            dp_start_written_after_last_fetch: false,
            sampled_sp_status: false,
            sp_interrupt_effect: None,
            dmem: Dmem::new(),
            rdram,
            dma_rdram_ranges: Vec::new(),
            sp_status: 0,
            sp_semaphore: false,
            dma_read_length: 0,
            dma_write_length: 0,
            dp_start: 0,
            dp_end: 0,
            dp_current: 0,
            dp_status: 0,
            dp_clock: 0,
            dp_busy: 0,
            dp_pipe_busy: 0,
            dp_tmem_busy: 0,
            dp_submissions: Vec::new(),
            rdram_storage_identity,
            rdram_read_epoch: RspRdramReadEpoch::INITIAL,
            rdram_before_images: BeforeImages::default(),
            rdram_writes: Vec::new(),
            dma_journal: Vec::new(),
            unpopulated_dma: Vec::new(),
            xbus_ranges_longer_than_dmem: 0,
            rdram_coherence_hook: None,
        }
    }

    /// Install a coherence hook invoked immediately before any SP DMA read or
    /// write accesses physical RDRAM.
    pub fn set_rdram_coherence_hook(&mut self, hook: Box<dyn RspRdramCoherenceHook + 'a>) {
        self.rdram_coherence_hook = Some(hook);
    }

    /// Capture every future-visible non-memory register and pending DPC
    /// submission, excluding diagnostic interpreter accounting.
    pub fn snapshot_architectural_state(&self) -> RspArchitecturalState {
        self.snapshot_registers::<true>()
    }

    pub(crate) fn poll_snapshot(&self) -> PollSnapshot {
        // run_tail stops comparing before MTC0 c3.. (write DMA or DPC
        // commands). Existing command payloads and before-images cannot
        // change. The first issue can still retime the last release.
        PollSnapshot {
            registers: self.snapshot_registers::<false>(),
            submissions: self.dp_submissions.len(),
            before_image_bytes: self.rdram_before_images.bytes.len(),
            last_release: self.dp_submissions.last().map(RspDpSubmission::release_cycle),
        }
    }

    fn snapshot_registers<const HISTORY: bool>(&self) -> RspArchitecturalState {
        RspArchitecturalState {
            gprs: self.ctx.r,
            dma_dram_address: self.ctx.dma_dram_address,
            dma_mem_address: self.ctx.dma_mem_address,
            dma_current_dram_address: self.ctx.dma_current_dram_address,
            dma_current_mem_address: self.ctx.dma_current_mem_address,
            dma_current_length: self.ctx.dma_current_length,
            jump_target: self.ctx.jump_target,
            resume_address: self.ctx.resume_address,
            resume_delay: self.ctx.resume_delay,
            vu: self.ctx.rsp.clone(),
            sp_status: self.sp_status,
            sp_semaphore: self.sp_semaphore,
            dma_read_length: self.dma_read_length,
            dma_write_length: self.dma_write_length,
            dp_start: self.dp_start,
            dp_end: self.dp_end,
            dp_current: self.dp_current,
            dp_status: self.dp_status,
            dp_clock: self.dp_clock,
            dp_busy: self.dp_busy,
            dp_pipe_busy: self.dp_pipe_busy,
            dp_tmem_busy: self.dp_tmem_busy,
            dp_submissions: if HISTORY {
                self.dp_submissions.clone()
            } else {
                Vec::new()
            },
            rdram_storage_identity: (!self.rdram_before_images.is_empty())
                .then_some(self.rdram_storage_identity),
            rdram_read_epoch: self.rdram_read_epoch,
            rdram_before_images: if HISTORY {
                self.rdram_before_images.clone()
            } else {
                BeforeImages::default()
            },
        }
    }

    /// Restore future-visible non-memory state while preserving this
    /// interpreter's diagnostic instruction count. RDRAM and its write-effect
    /// journal remain paired and unchanged; callers that need a clean effect
    /// boundary must restore into a freshly constructed lane.
    pub fn restore_architectural_state(&mut self, state: RspArchitecturalState) {
        if let Some(expected_identity) = state.rdram_storage_identity {
            assert_eq!(
                expected_identity,
                self.rdram_storage_identity,
                "RSP architectural state with temporal before-images belongs to different RDRAM storage: expected={expected_identity:?} actual={:?}",
                self.rdram_storage_identity
            );
        }
        self.ctx.r = state.gprs;
        self.ctx.dma_dram_address = state.dma_dram_address;
        self.ctx.dma_mem_address = state.dma_mem_address;
        self.ctx.dma_current_dram_address = state.dma_current_dram_address;
        self.ctx.dma_current_mem_address = state.dma_current_mem_address;
        self.ctx.dma_current_length = state.dma_current_length;
        self.ctx.jump_target = state.jump_target;
        self.ctx.resume_address = state.resume_address;
        self.ctx.resume_delay = state.resume_delay;
        self.ctx.rsp = state.vu;
        self.sp_status = state.sp_status;
        self.sp_semaphore = state.sp_semaphore;
        self.dma_read_length = state.dma_read_length;
        self.dma_write_length = state.dma_write_length;
        self.dp_start = state.dp_start;
        self.dp_end = state.dp_end;
        self.dp_current = state.dp_current;
        self.dp_status = state.dp_status;
        self.dp_clock = state.dp_clock;
        self.dp_busy = state.dp_busy;
        self.dp_pipe_busy = state.dp_pipe_busy;
        self.dp_tmem_busy = state.dp_tmem_busy;
        self.pending_release = false;
        self.dp_submissions = state.dp_submissions;
        self.rdram_read_epoch = state.rdram_read_epoch;
        self.rdram_before_images = state.rdram_before_images;
    }

    /// Capture complete non-memory state, including diagnostic accounting.
    pub fn snapshot_state(&self) -> RspMachineState {
        RspMachineState {
            architectural: self.snapshot_architectural_state(),
            diagnostic_steps: self.ctx.steps,
        }
    }

    /// Restore a snapshot while retaining this machine's checked RDRAM slice,
    /// admitted DMA ranges, and separately imported DMEM image.
    pub fn restore_state(&mut self, state: RspMachineState) {
        let RspMachineState {
            architectural,
            diagnostic_steps,
        } = state;
        self.restore_architectural_state(architectural);
        self.ctx.steps = diagnostic_steps;
    }

    /// Restrict SP DMA to explicitly admitted ranges in the supplied backing
    /// slice. Adjacent and overlapping ranges are merged so a rectangular row
    /// may cross a boundary only when the union is continuous.
    pub fn set_dma_rdram_ranges(&mut self, mut ranges: Vec<Range<usize>>) {
        assert!(
            !ranges.is_empty(),
            "RSP DMA requires at least one admitted RDRAM range"
        );
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        for range in &ranges {
            assert!(
                range.start < range.end && range.end <= self.rdram.len(),
                "RSP DMA admitted range {range:?} is invalid for backing length {:#x}",
                self.rdram.len()
            );
        }
        ranges.dedup_by(|next, previous| {
            if next.start > previous.end {
                return false;
            }
            previous.end = previous.end.max(next.end);
            true
        });
        self.dma_rdram_ranges = ranges;
    }

    /// Replace DMEM from an architectural, big-endian byte image.
    pub fn load_dmem_logical(&mut self, bytes: &[u8; DMEM_SIZE]) {
        for (address, byte) in bytes.iter().copied().enumerate() {
            self.dmem.write_bu(address as u32, byte);
        }
    }

    /// Export DMEM in architectural byte-address order.
    pub fn dmem_logical(&self) -> [u8; DMEM_SIZE] {
        core::array::from_fn(|address| self.dmem.read_bu(address as u32))
    }

    /// Install the persistent SP status image used when this interpreter run
    /// begins. BUSY/FULL remain owned by the outer device fabric.
    pub fn set_sp_status_raw(&mut self, status: u32) {
        self.sp_status = status;
    }

    /// Refresh fabric-owned transaction and pipeline flags in the RSP snapshot.
    pub fn sync_dpc_transaction_status(&mut self, live_dpc_status: u32) {
        fn64_runtime::device::sync_dpc_transaction_status(&mut self.dp_status, live_dpc_status);
    }

    /// Overlay the registers owned authoritatively by the outer device
    /// fabric while retaining scalar, vector, and continuation state.
    ///
    /// CPU MMIO and `osSpTaskLoad` may change these latches between two
    /// interpreter entries. Restoring their stale duplicate from the prior
    /// task would make the next CP0 read depend on which execution lane ran
    /// last. Pending interpreter-produced DPC submissions must be drained by
    /// the prior commit before the fabric image can replace their register
    /// context.
    pub fn overlay_device_execution_state(&mut self, state: fn64_runtime::RspExecutionState) {
        assert!(
            self.dp_submissions.is_empty(),
            "cannot overlay device-owned RSP registers with queued interpreter DPC submissions"
        );
        self.ctx.dma_mem_address = state.sp_dma_mem_addr.get().into();
        self.ctx.dma_dram_address = state.sp_dma_dram_addr.offset();
        self.publish_dma_readback(state.sp_dma_readback);
        self.sp_status = state.sp_status;
        self.sp_semaphore = state.sp_semaphore;
        self.dp_start = state.dpc_start;
        self.dp_end = state.dpc_end;
        self.dp_current = state.dpc_current;
        self.dp_status = state.dpc_status;
        self.dp_clock = state.dpc_clock;
        self.dp_busy = state.dpc_busy;
        self.dp_pipe_busy = state.dpc_pipe_busy;
        self.dp_tmem_busy = state.dpc_tmem_busy;
    }

    pub const fn sp_status(&self) -> u32 {
        self.sp_status
    }

    /// Inspect the semaphore without performing CP0's architectural
    /// read-and-set. This accessor is diagnostic-only.
    pub const fn sp_semaphore_latch(&self) -> bool {
        self.sp_semaphore
    }

    /// Loader execution before this segment, in RCP clocks.
    pub fn set_loader_cycles(&mut self, cycles: u64) {
        self.loader_cycles = cycles;
    }

    #[inline]
    fn finish_release(&mut self, end: u64) {
        if self.pending_release {
            // Pairing with the next instruction can move the MTC0 issue end.
            let last = self.dp_submissions.last_mut().expect("open DPC release");
            last.release_cycle = self.loader_cycles + end;
            self.pending_release = false;
        }
    }

    /// Command bytes already fetched by END. The last release cycle can
    /// still change until the next instruction issues or the queue drains.
    pub fn pending_dp_submissions(&self) -> &[RspDpSubmission] {
        &self.dp_submissions
    }

    /// Drain the DPC ranges produced since the last call.
    pub fn take_dp_submissions(&mut self) -> Vec<RspDpSubmission> {
        assert!(
            self.rdram_before_images.is_empty(),
            "take_dp_submissions cannot discard temporal RDRAM before-images; use take_deferred_dpc_history"
        );
        self.finish_release(self.pipeline.last_issue_end());
        core::mem::take(&mut self.dp_submissions)
    }

    /// Drain DPC ranges together with their move-only historical-read authority.
    pub fn take_deferred_dpc_history(&mut self) -> RspDeferredDpcHistory {
        self.finish_release(self.pipeline.last_issue_end());
        RspDeferredDpcHistory {
            submissions: core::mem::take(&mut self.dp_submissions),
            storage_identity: self.rdram_storage_identity,
            current_epoch: self.rdram_read_epoch,
            before_images: core::mem::take(&mut self.rdram_before_images),
        }
    }

    // -- Scalar register access (r0 hardwired zero) --

    /// Read scalar reg `n` (`r0` reads as 0).
    #[inline]
    pub fn reg(&self, n: u8) -> u32 {
        if n == 0 {
            0
        } else {
            self.ctx.r[n as usize]
        }
    }

    /// Write scalar reg `n` (writes to `r0` are ignored, modeling `$zero`).
    #[inline]
    pub fn set_reg(&mut self, n: u8, v: u32) {
        if n != 0 {
            self.ctx.r[n as usize] = v;
        }
    }

    // -- Scalar DMEM loads/stores (delegating to the swizzled accessors) --

    #[inline]
    pub fn load_b(&self, addr: u32) -> u32 {
        self.dmem.read_b(addr) as i32 as u32
    }
    #[inline]
    pub fn load_bu(&self, addr: u32) -> u32 {
        self.dmem.read_bu(addr) as u32
    }
    #[inline]
    pub fn load_h(&self, addr: u32) -> u32 {
        self.dmem.read_h(addr) as i32 as u32
    }
    #[inline]
    pub fn load_hu(&self, addr: u32) -> u32 {
        self.dmem.read_hu(addr) as u32
    }
    #[inline]
    pub fn load_w(&self, addr: u32) -> u32 {
        self.dmem.read_w(addr) as u32
    }
    #[inline]
    pub fn store_b(&mut self, addr: u32, v: u32) {
        self.dmem.write_b(addr, v as u8 as i8);
    }
    #[inline]
    pub fn store_h(&mut self, addr: u32, v: u32) {
        self.dmem.write_h(addr, v as u16 as i16);
    }
    #[inline]
    pub fn store_w(&mut self, addr: u32, v: u32) {
        self.dmem.write_w(addr, v as i32);
    }

    // -- CP2 scalar transfers --

    /// `mfc2 rt, vs[e]`: read the big-endian byte pair at byte-element `e`
    /// of vector `vs`, sign-extended into a 32-bit scalar. Element `e` is a
    /// BYTE index into the 16-byte register; the two bytes at `e` and `e+1`
    /// (wrapping) form the halfword (n64brew MFC2).
    pub fn mfc2(&self, vs: u8, e: u8) -> u32 {
        let bytes = vec_to_bytes(&self.ctx.rsp.regs.r[vs as usize]);
        let hi = bytes[(e as usize) & 0xF];
        let lo = bytes[(e as usize + 1) & 0xF];
        let h = ((hi as u16) << 8) | lo as u16;
        h as i16 as i32 as u32
    }

    /// `mtc2 rt, vs[e]`: write the low 16 bits of `val` into the byte pair at
    /// byte-element `e` of vector `vs`. At element 15 the low byte is dropped;
    /// unlike MFC2, the pair does not wrap (nemu64-test `op_mfc2_mtc2.rs`).
    pub fn mtc2(&mut self, vs: u8, e: u8, val: u32) {
        let mut bytes = vec_to_bytes(&self.ctx.rsp.regs.r[vs as usize]);
        for (byte, value) in bytes[(e as usize) & 0xF..]
            .iter_mut()
            .zip((val as u16).to_be_bytes())
        {
            *byte = value;
        }
        self.ctx.rsp.regs.r[vs as usize] = bytes_to_vec(&bytes);
    }

    /// `cfc2 rt, cd`: read a VU control register (0=VCO, 1=VCC, 2=VCE),
    /// sign-extended to 32 bits (the control regs read as signed 16-bit).
    pub fn cfc2(&self, cd: u8) -> u32 {
        let v: u16 = match cd {
            0 => self.ctx.rsp.flags.vco,
            1 => self.ctx.rsp.flags.vcc,
            2 => self.ctx.rsp.flags.vce as u16,
            _ => panic!("invalid RSP CFC2 control register c{cd}"),
        };
        v as i16 as i32 as u32
    }

    /// `ctc2 rt, cd`: write a VU control register from a scalar reg.
    pub fn ctc2(&mut self, cd: u8, val: u32) {
        match cd {
            0 => self.ctx.rsp.flags.vco = val as u16,
            1 => self.ctx.rsp.flags.vcc = val as u16,
            2 => self.ctx.rsp.flags.vce = val as u8,
            _ => panic!("invalid RSP CTC2 control register c{cd}"),
        }
    }

    // -- CP0 control registers (Programmer's Guide, Table 4-1) --

    /// Read one of the 16 RSP-view CP0 registers. Reading the semaphore
    /// returns its previous value and atomically sets it, as on hardware.
    pub fn read_cp0(&mut self, reg: u8) -> u32 {
        if reg == 4 && fn64_runtime::rcp_trace::active() {
            fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::SignalRead {
                status: self.sp_status,
                cycle: self.pipeline.cycles(),
            });
        }
        match reg {
            0 => self.ctx.dma_current_mem_address,
            1 => self.ctx.dma_current_dram_address,
            2 | 3 => self.ctx.dma_current_length,
            4 => {
                self.sampled_sp_status = true;
                self.sp_status
            }
            5 | 6 => 0, // synchronous DMA: FULL and BUSY are clear at boundaries
            7 => {
                let previous = u32::from(self.sp_semaphore);
                self.sp_semaphore = true;
                previous
            }
            8 => self.dp_start,
            9 => self.dp_end,
            10 => self.dp_current,
            11 => self.dp_status,
            12 => self.dp_clock,
            13 => self.dp_busy,
            14 => self.dp_pipe_busy,
            15 => self.dp_tmem_busy,
            _ => panic!("invalid RSP MFC0 register c{reg}"),
        }
    }

    /// Write one RSP-view CP0 register. A read-DMA into IMEM returns
    /// `SwapOverlay`; all other writes complete synchronously.
    pub fn write_cp0(&mut self, reg: u8, value: u32) -> Option<RspExitReason> {
        self.write_cp0_at_step(reg, value, RspDpEndStep::new(self.ctx.steps))
    }

    /// Write one RSP-view CP0 register with the execution lane's exact current
    /// diagnostic step. Generated and interpreted lanes call this only for an
    /// MTC0, avoiding a machine-field write on every retired instruction.
    pub fn write_cp0_at_step(
        &mut self,
        reg: u8,
        value: u32,
        step: RspDpEndStep,
    ) -> Option<RspExitReason> {
        if rsp_trace_cp0_enabled() && !super::content_safe_diagnostics() {
            eprintln!("[fn64-rsp-cp0] write c{reg}={value:#010x}");
        }
        match reg {
            0 => self.ctx.dma_mem_address = value & 0x1FF8,
            1 => self.ctx.dma_dram_address = value & 0x00FF_FFF8,
            2 => {
                self.dma_read_length = value;
                return self.dma_read(value);
            }
            3 => {
                self.dma_write_length = value;
                return self.dma_write(value);
            }
            4 => {
                if fn64_runtime::rcp_trace::active() {
                    fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::SignalWrite {
                        command: value,
                        cycle: self.pipeline.cycles(),
                    });
                }
                self.write_sp_status(value);
                if fn64_runtime::device::sp_status_command_sets_halt(value) {
                    return Some(RspExitReason::Halted);
                }
            }
            5 | 6 | 10 | 12 | 13 | 14 | 15 => {
                // Architecturally read-only registers ignore writes.
            }
            7 => self.sp_semaphore = false,
            8 => {
                self.dp_start = value & 0x00FF_FFF8;
                self.dp_start_written = true;
                self.dp_start_written_after_last_fetch = true;
                // The synchronous model is idle at every instruction
                // boundary, so a newly accepted START also becomes CURRENT.
                self.dp_current = self.dp_start;
            }
            9 => {
                self.dp_end = value & 0x00FF_FFF8;
                if fn64_runtime::rcp_trace::active() {
                    fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::DpcEnd {
                        end: self.dp_end,
                        cycle: self.pipeline.cycles(),
                    });
                }
                if self.dp_status & fn64_runtime::DPC_STATUS_FLUSH != 0 {
                    self.dp_current = self.dp_end;
                    return None;
                }
                // An XBUS range longer than DMEM cannot be a DMEM command
                // list. END keeps its DMEM offset, so an offset at or below
                // CURRENT fetches nothing (docs/HARDWARE-AMBIGUITY.md
                // section 8, an open differential).
                if self.dp_status & 1 != 0
                    && self.dp_current < self.dp_end
                    && (self.dp_end - self.dp_current) as usize > DMEM_SIZE
                {
                    let (current, end) = (self.dp_current, self.dp_end);
                    let offset = end & (DMEM_SIZE as u32 - 8);
                    assert!(
                        offset <= current,
                        "RSP XBUS DPC_END {end:#x} runs more than DMEM past CURRENT {current:#x} \
                         and its DMEM offset {offset:#x} lies above CURRENT (unmodeled, \
                         docs/HARDWARE-AMBIGUITY.md section 8)"
                    );
                    self.dp_end = offset;
                    self.xbus_ranges_longer_than_dmem = self.xbus_ranges_longer_than_dmem.saturating_add(1);
                }
                self.fetch_dpc_range(step);
            }
            11 => {
                let was_frozen = self.dp_status & fn64_runtime::DPC_STATUS_FREEZE != 0;
                self.write_dp_status(value);
                if was_frozen || self.dp_status & fn64_runtime::DPC_STATUS_FLUSH != 0 {
                    self.fetch_dpc_range(step);
                }
            }
            _ => panic!("invalid RSP MTC0 register c{reg}"),
        }
        None
    }

    fn fetch_dpc_range(&mut self, step: RspDpEndStep) {
        if self.dp_status & fn64_runtime::DPC_STATUS_FLUSH != 0 {
            self.dp_current = self.dp_end;
            return;
        }
        // END latches under FREEZE. Fetch bytes and advance CURRENT only
        // once the CPU or RSP clears FREEZE.
        if self.dp_status & fn64_runtime::DPC_STATUS_FREEZE != 0 || self.dp_current >= self.dp_end {
            return;
        }
        let start = self.dp_current;
        let end = self.dp_end;
        assert!(
            start < end && start.is_multiple_of(8) && end.is_multiple_of(8),
            "RSP DPC range [{start:#010x}, {end:#010x}) must be ordered and 8-byte aligned"
        );
        let xbus = self.dp_status & 1 != 0;
        // The renderer runs after the RSP reaches BREAK, while
        // hardware begins fetching at CMD_END or CLR_FREEZE. Capture here to
        // close the interleaving where a later SP DMA or an
        // earlier framebuffer write aliases and overwrites this
        // command range before deferred host rendering begins.
        let submission = if xbus {
            assert!(
                end as usize <= DMEM_SIZE,
                "RSP XBUS DPC range [{start:#05x}, {end:#05x}) exceeds DMEM"
            );
            let bytes = (start..end)
                .map(|address| self.dmem.read_bu(address))
                .collect();
            RspDpSubmission::from_xbus_bytes(start, end, bytes)
                .captured_at(self.rdram_read_epoch)
                .ended_at_step(step)
        } else {
            assert!(
                end as usize <= self.rdram.len(),
                "RSP DPC range end {end:#010x} exceeds RDRAM length {:#x}",
                self.rdram.len()
            );
            let words = (start..end)
                .step_by(4)
                .map(|address| {
                    u32::from_ne_bytes(
                        self.rdram[address as usize..address as usize + 4]
                            .try_into()
                            .expect("four RDRAM command bytes"),
                    )
                })
                .collect();
            RspDpSubmission::from_rdram_words(start, end, words)
                .captured_at(self.rdram_read_epoch)
                .ended_at_step(step)
        };
        fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Fetch {
            start,
            end,
            step: step.get(),
        });
        self.finish_release(self.pipeline.last_issue_end());
        self.dp_submissions.push(submission);
        self.dp_start_written_after_last_fetch = false;
        self.pending_release = true;
        // No RDP execution engine lives in fn64-audio. Model the
        // command DMA as instant so polling loops observe idle.
        self.dp_current = self.dp_end;
    }

    /// BREAK sets HALT and BROKE (Programmer's Guide, BREAK and Table 4-2).
    pub fn break_rsp(&mut self) {
        if fn64_runtime::rcp_trace::active() {
            fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Break {
                before: self.sp_status,
                cycle: self.pipeline.cycles(),
            });
        }
        self.sp_status |= 0x3;
    }

    /// Whether the program opened a new RDP command stream since the last
    /// call. The device drops a half command parked from the old stream.
    pub fn take_dp_start_written(&mut self) -> bool {
        std::mem::take(&mut self.dp_start_written)
    }

    /// Whether the program wrote `DP_START` after its last captured DPC range
    /// in this slice.
    pub fn take_dp_start_written_after_last_fetch(&mut self) -> bool {
        std::mem::take(&mut self.dp_start_written_after_last_fetch)
    }

    /// Whether the program read `SP_STATUS` since the last call. One that never
    /// does cannot see a yield request.
    pub fn take_sampled_sp_status(&mut self) -> bool {
        std::mem::take(&mut self.sampled_sp_status)
    }

    /// Per-kick publication log, excluded from retained architectural state.
    pub fn capture_signal_writes(&mut self) {
        self.signal_writes = Some(Vec::new());
        self.pending_signal = None;
    }

    /// End capture. A step limit or IMEM replacement can resume on this
    /// machine, so callers drain only once the kick ends.
    pub fn take_signal_writes(&mut self) -> Vec<fn64_runtime::device::SpSignalWrite> {
        self.finish_signal(self.pipeline.last_issue_end());
        self.signal_writes.take().unwrap_or_default()
    }

    /// Whether this capture has recorded at least one deferred `SP_STATUS`
    /// signal or interrupt command, including an open pair awaiting resolution.
    pub fn has_signal_writes(&self) -> bool {
        self.pending_signal.is_some()
            || self
                .signal_writes
                .as_ref()
                .is_some_and(|writes| !writes.is_empty())
    }

    #[inline(always)]
    pub(crate) fn issue_instruction(
        &mut self,
        timing: &crate::rsp::pipeline::OpTiming,
        pc: u32,
        slot: crate::rsp::pipeline::Slot,
    ) {
        let end = self.pipeline.issue_resolving_previous(timing, pc, slot);
        if self.pending_release || self.pending_signal.is_some() {
            self.finish_pending_events(end);
        }
    }

    #[cold]
    #[inline(never)]
    fn finish_pending_events(&mut self, end: u64) {
        self.finish_signal(end);
        self.finish_release(end);
    }

    pub(crate) fn record_signal_write(&mut self, command: u32) {
        let mut command = command & fn64_runtime::device::SP_DEFERRED_STATUS_COMMANDS;
        if fn64_runtime::device::decode_exclusive_clear_set(
            command,
            fn64_runtime::device::SP_CLR_INTR,
            fn64_runtime::device::SP_SET_INTR,
        )
        .is_none()
        {
            command &= !fn64_runtime::device::SP_INTR_COMMANDS;
        }
        if self.signal_writes.is_some() && command != 0 {
            self.pending_signal = Some(command);
        }
    }

    /// Drain the final `MI_INTR.SP` clear/set effect written via `MTC0 c4`
    /// (`SP_STATUS` bits 3/4) during this interpreter slice.
    pub fn take_sp_interrupt_effect(&mut self) -> Option<RspSpInterruptEffect> {
        self.sp_interrupt_effect.take()
    }

    #[inline]
    fn finish_signal(&mut self, end: u64) {
        if self.pending_signal.is_some() {
            self.publish_signal(end);
        }
    }

    #[cold]
    #[inline(never)]
    fn publish_signal(&mut self, end: u64) {
        if let Some(command) = self.pending_signal.take() {
            // Keep an open pair across interpreter slices. Only a resolved
            // cumulative RSP cycle can be converted to a device deadline.
            let writes = self.signal_writes.as_mut().expect("active signal capture");
            writes.push(fn64_runtime::device::SpSignalWrite {
                offset: fn64_runtime::Cycles::new(crate::rsp::rsp_cycles_to_master(end)),
                command,
            });
        }
    }

    fn write_sp_status(&mut self, command: u32) {
        match fn64_runtime::device::decode_exclusive_clear_set(
            command,
            fn64_runtime::device::SP_CLR_HALT,
            fn64_runtime::device::SP_SET_HALT,
        ) {
            Some(fn64_runtime::device::ExclusiveClearSetCommand::Clear) => {
                self.sp_status &= !1;
            }
            Some(fn64_runtime::device::ExclusiveClearSetCommand::Set) => {
                self.sp_status |= 1;
            }
            None => {}
        }
        if command & (1 << 2) != 0 {
            self.sp_status &= !(1 << 1); // clear BROKE; no set command exists
        }
        match fn64_runtime::device::decode_exclusive_clear_set(
            command,
            fn64_runtime::device::SP_CLR_INTR,
            fn64_runtime::device::SP_SET_INTR,
        ) {
            Some(fn64_runtime::device::ExclusiveClearSetCommand::Clear) => {
                self.sp_interrupt_effect = Some(RspSpInterruptEffect::Clear);
            }
            Some(fn64_runtime::device::ExclusiveClearSetCommand::Set) => {
                self.sp_interrupt_effect = Some(RspSpInterruptEffect::Set);
            }
            None => {}
        }
        fn64_runtime::device::apply_sp_status_flag_commands(&mut self.sp_status, command);
    }

    fn write_dp_status(&mut self, command: u32) {
        // RDP status write commands (Programmer's Guide, Table 4-5).
        set_clear_pair(&mut self.dp_status, command, 0, 1, 0); // XBUS DMEM DMA
        set_clear_pair(&mut self.dp_status, command, 2, 3, 1); // freeze
        set_clear_pair(&mut self.dp_status, command, 4, 5, 2); // flush
        if command & (1 << 6) != 0 {
            self.dp_tmem_busy = 0;
        }
        if command & (1 << 7) != 0 {
            self.dp_pipe_busy = 0;
        }
        if command & (1 << 8) != 0 {
            self.dp_busy = 0;
        }
        if command & (1 << 9) != 0 {
            self.dp_clock = 0;
        }
    }

    // -- CP2 vector loads --

    /// Execute a vector load into register `vt`. `base_val` is the value of
    /// the base scalar reg; `off` is the raw (unscaled) element offset from
    /// the instruction. The DMEM address is `base_val + off*scale` per op.
    pub fn vload(&mut self, op: VLoadOp, vt: u8, e: u8, base_val: u32, off: i16) {
        if let Some((addr, len)) = halfword_transfer(TransferLen::of_load(op), e, base_val, off) {
            let reg = &mut self.ctx.rsp.regs.r[vt as usize];
            let first = (e as usize & 0xF) / 2;
            if first == 0 && len == 16 {
                *reg = self.dmem.read_row(addr);
            } else {
                // A load stops at the end of the register.
                let end = (first + len / 2).min(LANES);
                self.dmem.read_aligned_halves(addr, &mut reg[first..end]);
            }
            return;
        }
        let mut bytes = vec_to_bytes(&self.ctx.rsp.regs.r[vt as usize]);
        let e = e as usize & 0xF;
        match op {
            // Elementwise byte-count loads: fill `n` bytes starting at element
            // `e`, from DMEM starting at addr, stopping at the end of the
            // register. Address = base + off*n.
            VLoadOp::Lbv => self.load_bytes(&mut bytes, e, 1, base_val, off, 1),
            VLoadOp::Lsv => self.load_bytes(&mut bytes, e, 2, base_val, off, 2),
            VLoadOp::Llv => self.load_bytes(&mut bytes, e, 4, base_val, off, 4),
            VLoadOp::Ldv => self.load_bytes(&mut bytes, e, 8, base_val, off, 8),
            VLoadOp::Lqv => {
                // Load up to the end of the current 16-byte DMEM row into the
                // register starting at element e.
                let addr = base_val.wrapping_add((off as i32 * 16) as u32);
                let row_bytes = 16 - (addr & 0xF) as usize;
                for (i, byte) in bytes[e..].iter_mut().take(row_bytes).enumerate() {
                    *byte = self.dmem.read_bu(addr.wrapping_add(i as u32));
                }
            }
            VLoadOp::Lrv => {
                // Load the bytes from the row start up to the addressed byte
                // into the tail of the register.
                let addr = base_val.wrapping_add((off as i32 * 16) as u32);
                let start = addr & !0xF;
                let count = (addr - start) as usize;
                let mut a = start;
                let first = 16i32 - count as i32 + e as i32;
                for byte in bytes.iter_mut().skip(first.max(0) as usize) {
                    *byte = self.dmem.read_bu(a);
                    a = a.wrapping_add(1);
                }
            }
            VLoadOp::Lpv | VLoadOp::Luv | VLoadOp::Lhv => {
                // One byte to a lane, in bits 15..8 (LPV) or 14..7. LHV takes
                // every other byte.
                let (scale, stride) = if op == VLoadOp::Lhv { (16, 2) } else { (8, 1) };
                let shift = if op == VLoadOp::Lpv { 8 } else { 7 };
                let window = ByteWindow::new(base_val, off, scale).before_element(e);
                self.ctx.rsp.regs.r[vt as usize] = std::array::from_fn(|lane| {
                    (u16::from(self.dmem.read_bu(window.at(lane * stride))) << shift) as i16
                });
                return;
            }
            VLoadOp::Lfv => {
                // Every fourth byte fills a whole register image, of which
                // the eight bytes from `e` are written.
                let window = ByteWindow::new(base_val, off, 16).before_element(e);
                let image = vec_to_bytes(&std::array::from_fn(|lane| {
                    let position = (lane & 3) * 4 + (lane & 4) * 2;
                    (u16::from(self.dmem.read_bu(window.at(position))) << 7) as i16
                }));
                let end = (e + 8).min(16);
                bytes[e..end].copy_from_slice(&image[e..end]);
            }
            VLoadOp::Ltv => {
                // Lane `i` of the register `e / 2 + i` places into the group.
                let window = ByteWindow::transposed(base_val, off, e);
                for lane in 0..LANES {
                    let reg = transpose_group(vt) + ((e / 2 + lane) & 7);
                    let value = [0, 1].map(|byte| self.dmem.read_bu(window.at(lane * 2 + byte)));
                    self.ctx.rsp.regs.r[reg][lane] = i16::from_be_bytes(value);
                }
                return;
            }
        }
        self.ctx.rsp.regs.r[vt as usize] = bytes_to_vec(&bytes);
    }

    /// Helper for the elementwise byte-count loads (LBV/LSV/LLV/LDV): copy
    /// `n` bytes from DMEM `base+off*scale` into the register's byte image
    /// starting at byte-element `e`. Bytes past the end of the register are
    /// not loaded, where a store wraps to its first byte.
    fn load_bytes(
        &self,
        bytes: &mut [u8; 16],
        e: usize,
        n: usize,
        base_val: u32,
        off: i16,
        scale: i32,
    ) {
        let addr = base_val.wrapping_add((off as i32 * scale) as u32);
        for (i, byte) in bytes[e..].iter_mut().take(n).enumerate() {
            *byte = self.dmem.read_bu(addr.wrapping_add(i as u32));
        }
    }

    // -- CP2 vector stores --

    /// Execute a vector store from register `vt`.
    pub fn vstore(&mut self, op: VStoreOp, vt: u8, e: u8, base_val: u32, off: i16) {
        let reg = self.ctx.rsp.regs.r[vt as usize];
        if let Some((addr, len)) = halfword_transfer(TransferLen::of_store(op), e, base_val, off) {
            let first = (e as usize & 0xF) / 2;
            let stored = if first == 0 && len == 16 {
                self.dmem.write_row(addr, &reg)
            } else {
                self.dmem
                    .write_aligned_halves(addr, (0..len / 2).map(|i| reg[(first + i) & 7]))
            };
            if stored {
                return;
            }
        }
        let bytes = vec_to_bytes(&reg);
        let e = e as usize & 0xF;
        match op {
            VStoreOp::Sbv => self.store_bytes(&bytes, e, 1, base_val, off, 1),
            VStoreOp::Ssv => self.store_bytes(&bytes, e, 2, base_val, off, 2),
            VStoreOp::Slv => self.store_bytes(&bytes, e, 4, base_val, off, 4),
            VStoreOp::Sdv => self.store_bytes(&bytes, e, 8, base_val, off, 8),
            VStoreOp::Sqv => {
                let addr = base_val.wrapping_add((off as i32 * 16) as u32);
                for i in 0..16 - (addr & 0xF) as usize {
                    self.dmem
                        .write_bu(addr.wrapping_add(i as u32), bytes[(e + i) & 0xF]);
                }
            }
            VStoreOp::Srv => {
                let addr = base_val.wrapping_add((off as i32 * 16) as u32);
                let start = addr & !0xF;
                let count = (addr - start) as usize;
                let first = (16 - count + e) & 0xF;
                for (i, idx) in (first..).take(count).enumerate() {
                    self.dmem
                        .write_bu(start.wrapping_add(i as u32), bytes[idx & 0xF]);
                }
            }
            VStoreOp::Spv | VStoreOp::Suv => {
                // Packed store: 8 lanes -> 8 bytes.
                let addr = base_val.wrapping_add((off as i32 * 8) as u32);
                for i in 0..LANES {
                    let index = (e + i) & 0xF;
                    let lane = reg[index & 7] as u16;
                    let b = match (op, index < 8) {
                        (VStoreOp::Spv, true) | (VStoreOp::Suv, false) => (lane >> 8) as u8,
                        _ => (lane >> 7) as u8,
                    };
                    self.dmem.write_bu(addr.wrapping_add(i as u32), b);
                }
            }
            VStoreOp::Shv => {
                let window = ByteWindow::new(base_val, off, 16);
                for i in 0..LANES {
                    let hi = bytes[(e + i * 2) & 0xF];
                    let lo = bytes[(e + i * 2 + 1) & 0xF];
                    self.dmem.write_bu(window.at(i * 2), (hi << 1) | (lo >> 7));
                }
            }
            VStoreOp::Sfv => {
                let window = ByteWindow::new(base_val, off, 16);
                let values = sfv_lanes(e).map_or([0; 4], |lanes| {
                    lanes.map(|lane| (reg[lane] as u16 >> 7) as u8)
                });
                for (i, value) in values.into_iter().enumerate() {
                    self.dmem.write_bu(window.at(i * 4), value);
                }
            }
            VStoreOp::Swv => {
                let window = ByteWindow::new(base_val, off, 16);
                for i in 0..16 {
                    self.dmem.write_bu(window.at(i), bytes[(e + i) & 0xF]);
                }
            }
            VStoreOp::Stv => {
                // Lane `i` of the register `e / 2 + i` places into the group.
                let window = ByteWindow::new(base_val, off, 16);
                for lane in 0..LANES {
                    let reg = transpose_group(vt) + ((e / 2 + lane) & 7);
                    let value = self.ctx.rsp.regs.r[reg][lane].to_be_bytes();
                    for (byte, value) in value.into_iter().enumerate() {
                        self.dmem.write_bu(window.at(lane * 2 + byte), value);
                    }
                }
            }
        }
    }

    fn store_bytes(
        &mut self,
        bytes: &[u8; 16],
        e: usize,
        n: usize,
        base_val: u32,
        off: i16,
        scale: i32,
    ) {
        let addr = base_val.wrapping_add((off as i32 * scale) as u32);
        for i in 0..n {
            self.dmem
                .write_bu(addr.wrapping_add(i as u32), bytes[(e + i) & 0xF]);
        }
    }

    // -- DMA engine (SET_DMA_* / DO_DMA_*) --

    /// Install the DRAM (rdram) DMA address as host-supplied machine state:
    /// both the pending latch and its readback. A guest `SP_DRAM_ADDR` write
    /// goes through [`Self::write_cp0`] and changes only the latch.
    #[inline]
    pub fn set_dma_dram(&mut self, addr: u32) {
        self.ctx.dma_dram_address = addr;
        self.ctx.dma_current_dram_address = addr;
    }
    /// Install the RSP MEM (DMEM/IMEM) DMA address; see
    /// [`Self::set_dma_dram`].
    #[inline]
    pub fn set_dma_mem(&mut self, addr: u32) {
        self.ctx.dma_mem_address = addr;
        self.ctx.dma_current_mem_address = addr;
    }

    /// Publish the registers a finished transfer leaves readable.
    ///
    /// The pending latches keep the last written values, so a length write
    /// that rewrites neither address repeats from there (n64brew RSP
    /// interface, "Double buffering"; ISC ares `n64/rsp/dma.cpp`).
    fn retire_dma(&mut self, direction: fn64_runtime::SpDmaDirection, encoded_len: u32) {
        let request = fn64_runtime::SpDmaRequest {
            direction,
            mem_addr: fn64_runtime::RspMemAddr::from_register(self.ctx.dma_mem_address)
                .dma_aligned(),
            dram_addr: fn64_runtime::RdramAddr::from_offset(
                self.ctx.dma_dram_address & 0x00FF_FFF8,
            ),
            encoded_len,
        };
        self.publish_dma_readback(request.readback_at_end());
    }

    fn publish_dma_readback(&mut self, readback: fn64_runtime::SpDmaReadback) {
        self.ctx.dma_current_mem_address = readback.mem_addr.get().into();
        self.ctx.dma_current_dram_address = readback.dram_addr.offset();
        self.ctx.dma_current_length = readback.length;
    }

    /// `DO_DMA_READ` (`SP_RD_LEN` write): copy `len+1` bytes from rdram at
    /// `dma_dram_address` into DMEM at `dma_mem_address & 0xFFF`. If the MEM
    /// address targets IMEM (`& 0x1000`), this is an overlay swap the caller
    /// must resolve — returns `Some(RspExitReason::SwapOverlay)`; the recomp
    /// loop propagates it. Otherwise returns `None`.
    ///
    /// `len` is the raw length/count/skip encoding. The hardware forces the
    /// low three address bits to zero and the low three length bits to one.
    pub fn dma_read(&mut self, len: u32) -> Option<RspExitReason> {
        #[cfg(feature = "field-costs")]
        let _dma = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Dma);
        if fn64_runtime::rcp_trace::active() {
            fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Dma {
                to_rdram: false,
                dram: self.ctx.dma_dram_address & 0x00ff_fff8,
                sp: self.ctx.dma_mem_address,
                descriptor: len,
                cycle: self.pipeline.cycles(),
            });
        }
        self.dma_read_length = len;
        let (line_len, lines, skip) = decode_dma_length(len);
        let mut dram = self.ctx.dma_dram_address as usize & 0x00FF_FFF8;
        let mut mem = self.ctx.dma_mem_address as usize & (DMEM_SIZE - 8);
        let unpopulated = check_dma_rdram_range(
            "read",
            self.rdram.len(),
            &self.dma_rdram_ranges,
            dram,
            DmaTransfer {
                descriptor: len,
                line_len,
                lines,
                skip,
            },
        );
        self.note_unpopulated(RspDmaDirection::Read, unpopulated);
        if let Some(hook) = self.rdram_coherence_hook.as_deref_mut() {
            let span = clip_span_to_backing(
                RspRdramDmaSpan::from_transfer(dram, line_len, lines, skip),
                self.rdram.len(),
            );
            if span.end() > span.start() {
                hook.before_dma(RspDmaAccessKind::ReadFromRdram, span, self.rdram);
            }
        }
        self.dma_journal.push(RspDmaJournalEntry {
            direction: RspDmaDirection::Read,
            effective_dram_address: dram as u32,
            sp_mem_address: self.ctx.dma_mem_address & 0x1ff8,
            raw_length_descriptor: len,
        });
        trace_dma(|| DmaTrace {
            direction: if self.ctx.dma_mem_address & 0x1000 != 0 {
                "read-imem"
            } else {
                "read-dmem"
            },
            dram,
            mem,
            descriptor: len,
            line_len,
            lines,
            skip,
            checksum: checksum_rdram(self.rdram, dram, line_len, lines, skip),
        });
        trace_dma_words(self.rdram, dram, line_len, lines, skip);
        if self.ctx.dma_mem_address & 0x1000 != 0 {
            return Some(RspExitReason::SwapOverlay);
        }
        for _ in 0..lines {
            let populated = populated_line_len(dram, line_len, self.rdram.len());
            let first = populated.min(DMEM_SIZE - mem);
            if populated != 0 {
                let (head, tail) = self.dmem.as_bytes_mut().split_at_mut(mem);
                tail[..first].copy_from_slice(&self.rdram[dram..dram + first]);
                head[..populated - first].copy_from_slice(&self.rdram[dram + first..dram + populated]);
            }
            for i in populated..line_len {
                self.dmem.as_bytes_mut()[(mem + i) & (DMEM_SIZE - 1)] = 0;
            }
            dram = dram.wrapping_add(line_len + skip);
            mem = (mem + line_len) & (DMEM_SIZE - 1);
        }
        self.retire_dma(fn64_runtime::SpDmaDirection::RdramToRsp, len);
        None
    }

    /// Describe the IMEM destination of the read-DMA which returned
    /// [`RspExitReason::SwapOverlay`]. The caller uses this before completing
    /// the DMA to identify the first instruction belonging to the new ucode.
    pub fn pending_imem_dma_span(&self) -> ImemDmaSpan {
        assert!(
            self.ctx.dma_mem_address & 0x1000 != 0,
            "pending_imem_dma_span called without an IMEM destination"
        );
        let (line_len, lines, _) = decode_dma_length(self.dma_read_length);
        ImemDmaSpan {
            start: self.ctx.dma_mem_address as usize & (DMEM_SIZE - 8),
            byte_len: line_len
                .checked_mul(lines)
                .expect("IMEM DMA destination length overflow"),
        }
    }

    /// Complete the IMEM DMA which caused [`RspExitReason::SwapOverlay`].
    ///
    /// The interpreter pauses before replacing executable memory. The outer
    /// runtime supplies its persistent architectural IMEM image here; this
    /// method applies the pending rectangular DMA in the native-word backing
    /// layout shared by RDRAM and RSP memory, then converts it back to logical
    /// byte order and advances the CP0 DMA address registers.
    pub fn complete_imem_dma(&mut self, imem: &mut [u8; DMEM_SIZE]) {
        #[cfg(feature = "field-costs")]
        let _dma = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Dma);
        assert!(
            self.ctx.dma_mem_address & 0x1000 != 0,
            "complete_imem_dma called without an IMEM destination"
        );
        let (line_len, lines, skip) = decode_dma_length(self.dma_read_length);
        let mut dram = self.ctx.dma_dram_address as usize & 0x00FF_FFF8;
        let mut mem = self.ctx.dma_mem_address as usize & (DMEM_SIZE - 8);
        let unpopulated = check_dma_rdram_range(
            "read-imem completion",
            self.rdram.len(),
            &self.dma_rdram_ranges,
            dram,
            DmaTransfer {
                descriptor: self.dma_read_length,
                line_len,
                lines,
                skip,
            },
        );
        self.note_unpopulated(RspDmaDirection::Read, unpopulated);
        if let Some(hook) = self.rdram_coherence_hook.as_deref_mut() {
            let span = clip_span_to_backing(
                RspRdramDmaSpan::from_transfer(dram, line_len, lines, skip),
                self.rdram.len(),
            );
            if span.end() > span.start() {
                hook.before_dma(RspDmaAccessKind::ReadFromRdram, span, self.rdram);
            }
        }
        // Write directly into logical (big-endian) IMEM via the word-XOR-3
        // address mapping instead of byte-swapping the entire 4 KiB bank twice.
        for _ in 0..lines {
            let mut i = 0;
            // Fast 4-byte word path when both addresses are word-aligned and
            // stay inside RDRAM without wrapping past IMEM end.
            if (mem & 3) == 0 && (dram & 3) == 0 && mem + line_len <= DMEM_SIZE && dram + line_len <= self.rdram.len() {
                while i + 4 <= line_len {
                    let word = u32::from_le_bytes([
                        self.rdram[dram + i],
                        self.rdram[dram + i + 1],
                        self.rdram[dram + i + 2],
                        self.rdram[dram + i + 3],
                    ]);
                    imem[mem + i..mem + i + 4].copy_from_slice(&word.to_be_bytes());
                    i += 4;
                }
            }
            while i < line_len {
                imem[((mem + i) & (DMEM_SIZE - 1)) ^ 3] =
                    self.rdram.get(dram + i).copied().unwrap_or(0);
                i += 1;
            }
            dram = dram.wrapping_add(line_len + skip);
            mem = (mem + line_len) & (DMEM_SIZE - 1);
        }
        self.retire_dma(fn64_runtime::SpDmaDirection::RdramToRsp, self.dma_read_length);
    }

    /// `DO_DMA_WRITE` (`SP_WR_LEN` write): copy `len+1` bytes from DMEM at
    /// `dma_mem_address & 0xFFF` back to rdram at `dma_dram_address`. If the
    /// MEM address selects IMEM (`& 0x1000`) the source is memory this machine
    /// does not own: returns `Some(RspExitReason::ImemDmaWrite)` without side
    /// effects, and the caller finishes it with
    /// [`Self::complete_imem_dma_write`].
    pub fn dma_write(&mut self, len: u32) -> Option<RspExitReason> {
        #[cfg(feature = "field-costs")]
        let _dma = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Dma);
        if fn64_runtime::rcp_trace::active() {
            fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Dma {
                to_rdram: true,
                dram: self.ctx.dma_dram_address & 0x00ff_fff8,
                sp: self.ctx.dma_mem_address,
                descriptor: len,
                cycle: self.pipeline.cycles(),
            });
        }
        self.dma_write_length = len;
        if self.ctx.dma_mem_address & 0x1000 != 0 {
            return Some(RspExitReason::ImemDmaWrite);
        }
        self.write_rsp_memory_to_rdram(len, None);
        None
    }

    /// Complete the IMEM-sourced write-DMA which caused
    /// [`RspExitReason::ImemDmaWrite`], reading the caller's logical
    /// (big-endian) IMEM image. `SP_MEM_ADDR` reads keep the IMEM select.
    pub fn complete_imem_dma_write(&mut self, imem: &[u8; DMEM_SIZE]) {
        #[cfg(feature = "field-costs")]
        let _dma = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Dma);
        assert!(
            self.ctx.dma_mem_address & 0x1000 != 0,
            "complete_imem_dma_write called without an IMEM source"
        );
        let mut backing = [0u8; DMEM_SIZE];
        for logical in 0..DMEM_SIZE {
            backing[logical ^ 3] = imem[logical];
        }
        self.write_rsp_memory_to_rdram(self.dma_write_length, Some(&backing));
    }

    /// The shared write-DMA body. `imem_backing` is the IMEM source in the
    /// native-word layout DMEM and RDRAM share; `None` sources DMEM.
    fn write_rsp_memory_to_rdram(&mut self, len: u32, imem_backing: Option<&[u8; DMEM_SIZE]>) {
        let (line_len, lines, skip) = decode_dma_length(len);
        let mut dram = self.ctx.dma_dram_address as usize & 0x00FF_FFF8;
        let mut mem = self.ctx.dma_mem_address as usize & (DMEM_SIZE - 8);
        let unpopulated = check_dma_rdram_range(
            "write",
            self.rdram.len(),
            &self.dma_rdram_ranges,
            dram,
            DmaTransfer {
                descriptor: len,
                line_len,
                lines,
                skip,
            },
        );
        self.note_unpopulated(RspDmaDirection::Write, unpopulated);
        if let Some(hook) = self.rdram_coherence_hook.as_deref_mut() {
            let span = clip_span_to_backing(
                RspRdramDmaSpan::from_transfer(dram, line_len, lines, skip),
                self.rdram.len(),
            );
            if span.end() > span.start() {
                hook.before_dma(RspDmaAccessKind::WriteToRdram, span, self.rdram);
            }
        }
        self.dma_journal.push(RspDmaJournalEntry {
            direction: RspDmaDirection::Write,
            effective_dram_address: dram as u32,
            sp_mem_address: self.ctx.dma_mem_address & 0x1ff8,
            raw_length_descriptor: len,
        });
        trace_dma(|| DmaTrace {
            direction: if imem_backing.is_some() {
                "write-imem"
            } else {
                "write"
            },
            dram,
            mem,
            descriptor: len,
            line_len,
            lines,
            skip,
            checksum: checksum_rsp_memory(
                imem_backing.unwrap_or(self.dmem.as_bytes()),
                mem,
                line_len,
                lines,
            ),
        });
        for _ in 0..lines {
            let populated = populated_line_len(dram, line_len, self.rdram.len());
            if populated == 0 {
                // Past installed RDRAM the write is discarded (see
                // `check_dma_rdram_range`); the address still advances.
                dram = dram.wrapping_add(line_len + skip);
                mem = (mem + line_len) & (DMEM_SIZE - 1);
                continue;
            }
            let after_epoch = self.rdram_read_epoch.checked_next();
            if !self.dp_submissions.is_empty() {
                self.rdram_before_images
                    .record(after_epoch, dram, &self.rdram[dram..dram + populated])
                    .unwrap_or_else(|error| match error {
                        TemporalHistoryCapacityError::EntryLimit { current, added, limit } => panic!(
                            "RSP temporal RDRAM before-image entry limit before SP DMA mutation: current={current} added={added} limit={limit}"
                        ),
                        TemporalHistoryCapacityError::ByteLimit { current, added, limit } => panic!(
                            "RSP temporal RDRAM before-image byte limit before SP DMA mutation: current={current} added={added} limit={limit}"
                        ),
                    });
            }
            let source = imem_backing.unwrap_or(self.dmem.as_bytes());
            let first = populated.min(DMEM_SIZE - mem);
            let (tail, head) = self.rdram[dram..dram + populated].split_at_mut(first);
            tail.copy_from_slice(&source[mem..mem + first]);
            head.copy_from_slice(&source[..populated - first]);
            self.rdram_read_epoch = after_epoch;
            self.record_rdram_write(dram, populated);
            dram = dram.wrapping_add(line_len + skip);
            mem = (mem + line_len) & (DMEM_SIZE - 1);
        }
        self.retire_dma(fn64_runtime::SpDmaDirection::RspToRdram, len);
    }

    fn note_unpopulated(&mut self, direction: RspDmaDirection, span: Option<UnpopulatedSpan>) {
        if let Some(span) = span {
            self.unpopulated_dma.push(RspUnpopulatedDma {
                direction,
                first_dram_address: span.first as u32,
                bytes: span.bytes as u32,
            });
        }
    }

    /// Drain the count of XBUS DPC_END writes that ran more than DMEM past
    /// CURRENT and fetched nothing (docs/HARDWARE-AMBIGUITY.md section 8).
    pub fn take_xbus_ranges_longer_than_dmem(&mut self) -> u32 {
        std::mem::take(&mut self.xbus_ranges_longer_than_dmem)
    }

    /// Drain transfers that reached past installed RDRAM since the last drain.
    pub fn take_unpopulated_dma(&mut self) -> Vec<RspUnpopulatedDma> {
        std::mem::take(&mut self.unpopulated_dma)
    }

    fn record_rdram_write(&mut self, start: usize, len: usize) {
        let mut merged_start = start;
        let mut merged_end = start
            .checked_add(len)
            .expect("validated RSP DMA write span overflow");

        // DMA descriptors may move backward or revisit an earlier range. Keep
        // the effect journal canonical here so later JIT invalidation and
        // speculative outcome extraction cannot lose a non-monotonic write.
        let first = self
            .rdram_writes
            .partition_point(|&(_, existing_end)| existing_end < merged_start);
        let mut after = first;
        while let Some(&(existing_start, existing_end)) = self.rdram_writes.get(after) {
            if existing_start > merged_end {
                break;
            }
            merged_start = merged_start.min(existing_start);
            merged_end = merged_end.max(existing_end);
            after += 1;
        }
        self.rdram_writes
            .splice(first..after, [(merged_start, merged_end)]);
    }

    /// Drain the sorted, disjoint RDRAM write coverage produced by SP DMA.
    pub fn take_rdram_writes(&mut self) -> Vec<(usize, usize)> {
        std::mem::take(&mut self.rdram_writes)
    }

    /// Drain diagnostic observations without changing architectural state.
    pub fn take_dma_journal(&mut self) -> Vec<RspDmaJournalEntry> {
        std::mem::take(&mut self.dma_journal)
    }

    /// Convenience accessor for the VU state the compute-op dispatcher wants.
    #[inline]
    pub fn vu(&mut self) -> &mut VuState {
        &mut self.ctx.rsp
    }
}

fn set_clear_pair(state: &mut u32, command: u32, clear_cmd: u32, set_cmd: u32, bit: u32) {
    if command & (1 << clear_cmd) != 0 {
        *state &= !(1 << bit);
    }
    if command & (1 << set_cmd) != 0 {
        *state |= 1 << bit;
    }
}

fn decode_dma_length(value: u32) -> (usize, usize, usize) {
    let line_len = (((value & 0x0FFF) | 7) + 1) as usize;
    let lines = (((value >> 12) & 0xFF) + 1) as usize;
    let skip = ((value >> 20) & 0x0FF8) as usize;
    (line_len, lines, skip)
}

#[derive(Clone, Copy)]
struct DmaTransfer {
    descriptor: u32,
    line_len: usize,
    lines: usize,
    skip: usize,
}

/// Bytes of one DMA line that lie in the populated backing.
fn populated_line_len(line_start: usize, line_len: usize, rdram_len: usize) -> usize {
    rdram_len.saturating_sub(line_start).min(line_len)
}

/// Unpopulated RDRAM seen by one transfer: the first address and byte count.
#[derive(Clone, Copy)]
struct UnpopulatedSpan {
    first: usize,
    bytes: usize,
}

/// Validates every line of a rectangular SP DMA and reports the part of it that
/// lies past the supplied backing.
///
/// The RSP DMA engine addresses 24 bits, so a guest can name RDRAM that is not
/// installed (an 8 MiB console has nothing at `0x0080_0000..0x03F0_0000`).
/// Hardware completes such a transfer: reads return zero and writes are
/// discarded (the CPU path already models this, `DESIGN.md` unpopulated RDRAM,
/// N64brew Memory Map / ISC ares). Only the populated part of a line is
/// checked against the admitted ranges.
fn check_dma_rdram_range(
    direction: &str,
    rdram_len: usize,
    admitted_ranges: &[Range<usize>],
    dram: usize,
    transfer: DmaTransfer,
) -> Option<UnpopulatedSpan> {
    let DmaTransfer {
        descriptor,
        line_len,
        lines,
        skip,
    } = transfer;
    let stride = line_len
        .checked_add(skip)
        .expect("RSP DMA line stride overflow");
    let mut unpopulated: Option<UnpopulatedSpan> = None;
    for line in 0..lines {
        let line_start = line
            .checked_mul(stride)
            .and_then(|offset| dram.checked_add(offset))
            .unwrap_or_else(|| {
                panic!(
                    "RSP DMA {direction} address overflow: DRAM {dram:#08x}, descriptor \
                     {descriptor:#010x}, line_len {line_len}, lines {lines}, skip {skip}"
                )
            });
        let line_end = line_start.checked_add(line_len).unwrap_or_else(|| {
            panic!(
                "RSP DMA {direction} range overflow: DRAM {dram:#08x}, descriptor \
                 {descriptor:#010x}, line_len {line_len}, lines {lines}, skip {skip}"
            )
        });
        let populated = populated_line_len(line_start, line_len, rdram_len);
        if populated < line_len {
            let first = line_start + populated;
            let span = unpopulated.get_or_insert(UnpopulatedSpan { first, bytes: 0 });
            span.bytes += line_len - populated;
        }
        if populated == 0 {
            continue;
        }
        let populated_end = line_start + populated;
        assert!(
            admitted_ranges.is_empty()
                || admitted_ranges
                    .iter()
                    .any(|range| line_start >= range.start && populated_end <= range.end),
            "RSP DMA {direction} line {line} range [{line_start:#08x}, {line_end:#08x}) is outside \
             admitted RDRAM ranges {admitted_ranges:?} (backing length {rdram_len:#x}): descriptor \
             {descriptor:#010x}, line_len {line_len}, lines {lines}, skip {skip}"
        );
    }
    unpopulated
}

/// The part of a coherence span that lies in the populated backing.
fn clip_span_to_backing(span: RspRdramDmaSpan, rdram_len: usize) -> RspRdramDmaSpan {
    let end = span.end().min(rdram_len);
    RspRdramDmaSpan { start: span.start().min(end), end }
}

struct DmaTrace {
    direction: &'static str,
    dram: usize,
    mem: usize,
    descriptor: u32,
    line_len: usize,
    lines: usize,
    skip: usize,
    checksum: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DmaTraceConfig {
    limit: u64,
}

#[inline]
fn rsp_trace_cp0_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| crate::diag_env::diag_env_present("RSP_TRACE_CP0"))
}

#[inline]
fn dma_trace_config() -> Option<DmaTraceConfig> {
    static CONFIG: OnceLock<Option<DmaTraceConfig>> = OnceLock::new();
    *CONFIG.get_or_init(|| match crate::diag_env::diag_env("RSP_TRACE_DMA") {
        Some(_) => {
            parse_dma_trace_config(true, crate::diag_env::diag_env("RSP_TRACE_DMA_LIMIT").as_deref())
        }
        None => None,
    })
}

fn parse_dma_trace_config(enabled: bool, limit: Option<&str>) -> Option<DmaTraceConfig> {
    enabled.then(|| DmaTraceConfig {
        limit: limit
            .map(|raw| {
                raw.parse::<u64>().unwrap_or_else(|_| {
                    panic!("RSP_TRACE_DMA_LIMIT must be an integer, got {raw:?}")
                })
            })
            .unwrap_or(u64::MAX),
    })
}

#[inline]
fn dma_trace_words_limit() -> Option<usize> {
    static LIMIT: OnceLock<Option<usize>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        crate::diag_env::diag_env("RSP_TRACE_DMA_WORDS").map(|raw| {
            raw.parse::<usize>()
                .unwrap_or_else(|_| panic!("RSP_TRACE_DMA_WORDS must be an integer, got {raw:?}"))
        })
    })
}

fn build_dma_trace<T>(
    config: Option<DmaTraceConfig>,
    content_safe: bool,
    sequence: &AtomicU64,
    build: impl FnOnce() -> T,
) -> Option<(u64, T)> {
    if content_safe {
        return None;
    }
    let config = config?;
    let seq = sequence.fetch_add(1, Ordering::Relaxed);
    if seq >= config.limit {
        return None;
    }
    Some((seq, build()))
}

fn trace_dma(build: impl FnOnce() -> DmaTrace) {
    let config = dma_trace_config();
    if config.is_none() {
        return;
    }
    let Some((seq, trace)) = build_dma_trace(
        config,
        super::content_safe_diagnostics(),
        &DMA_TRACE_SEQ,
        build,
    ) else {
        return;
    };
    let DmaTrace {
        direction,
        dram,
        mem,
        descriptor,
        line_len,
        lines,
        skip,
        checksum,
    } = trace;
    eprintln!(
        "[fn64-audio/rsp] dma#{} {direction} dram=0x{dram:06x} mem=0x{mem:03x} desc=0x{descriptor:08x} line_len={line_len} lines={lines} skip={skip} checksum=0x{checksum:016x}",
        seq + 1
    );
}

fn trace_dma_words(rdram: &[u8], mut dram: usize, line_len: usize, lines: usize, skip: usize) {
    let Some(limit) = dma_trace_words_limit() else {
        return;
    };
    if super::content_safe_diagnostics() {
        return;
    }
    let mut words = Vec::new();
    for _ in 0..lines {
        let start = dram.min(rdram.len());
        let end = (dram + line_len).min(rdram.len());
        for bytes in rdram[start..end].chunks(4) {
            let mut native = [0u8; 4];
            native[..bytes.len()].copy_from_slice(bytes);
            words.push(u32::from_ne_bytes(native));
            if words.len() == limit {
                break;
            }
        }
        if words.len() == limit {
            break;
        }
        dram += line_len + skip;
    }
    eprintln!("[fn64-audio/rsp] dma source words={words:08x?}");
}

fn checksum_rdram(
    rdram: &[u8],
    mut dram: usize,
    line_len: usize,
    lines: usize,
    skip: usize,
) -> u64 {
    let mut checksum = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..lines {
        for i in 0..line_len {
            checksum ^= u64::from(rdram.get(dram + i).copied().unwrap_or(0));
            checksum = checksum.wrapping_mul(0x100_0000_01b3);
        }
        dram = dram.wrapping_add(line_len + skip);
    }
    checksum
}

fn checksum_rsp_memory(
    bytes: &[u8; DMEM_SIZE],
    mut mem: usize,
    line_len: usize,
    lines: usize,
) -> u64 {
    let mut checksum = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..lines {
        for i in 0..line_len {
            checksum ^= u64::from(bytes[(mem + i) & (DMEM_SIZE - 1)]);
            checksum = checksum.wrapping_mul(0x100_0000_01b3);
        }
        mem = (mem + line_len) & (DMEM_SIZE - 1);
    }
    checksum
}

/// The DMEM the packed loads, SHV and the fourth, wrap and transpose
/// transfers address: 16 bytes from the 8-byte boundary at or below the
/// effective address, within which every byte position wraps.
#[derive(Clone, Copy)]
struct ByteWindow {
    base: u32,
    offset: u32,
}

impl ByteWindow {
    fn new(base_val: u32, off: i16, scale: i32) -> Self {
        let addr = base_val.wrapping_add((i32::from(off) * scale) as u32);
        Self {
            base: addr & !7,
            offset: addr & 7,
        }
    }

    /// The window as a transpose load sees it. The low three address bits are
    /// ignored, and element `e` moves the first byte forward.
    fn transposed(base_val: u32, off: i16, e: usize) -> Self {
        let addr = base_val.wrapping_add((i32::from(off) * 16) as u32);
        Self {
            base: addr & !7,
            offset: (addr & 8) + e as u32,
        }
    }

    /// The window of a load into byte element `e`, whose bytes move back by it.
    fn before_element(self, e: usize) -> Self {
        Self {
            offset: self.offset + 16 - e as u32,
            ..self
        }
    }

    /// DMEM address of byte `position`.
    fn at(self, position: usize) -> u32 {
        self.base
            .wrapping_add((self.offset + position as u32) & 0xF)
    }
}

/// The four lanes SFV stores for element `e`. Every other element stores
/// zeros.
const fn sfv_lanes(e: usize) -> Option<[usize; 4]> {
    match e {
        0 | 15 => Some([0, 1, 2, 3]),
        1 => Some([6, 7, 4, 5]),
        4 => Some([1, 2, 3, 0]),
        5 => Some([7, 4, 5, 6]),
        8 => Some([4, 5, 6, 7]),
        11 => Some([3, 0, 1, 2]),
        12 => Some([5, 6, 7, 4]),
        _ => None,
    }
}

/// The first of the eight registers a transpose transfer to or from `vt`
/// touches.
const fn transpose_group(vt: u8) -> usize {
    (vt & 0x18) as usize
}

/// How far a contiguous vector transfer reaches from its first DMEM byte.
#[derive(Clone, Copy)]
enum TransferLen {
    /// `L[sld]v`/`S[sld]v`: this many bytes, which also scale the offset.
    Fixed(usize),
    /// `lqv`/`sqv`: to the end of the 16-byte DMEM row.
    Row,
}

impl TransferLen {
    #[inline(always)]
    fn of_load(op: VLoadOp) -> Option<Self> {
        match op {
            VLoadOp::Lsv => Some(Self::Fixed(2)),
            VLoadOp::Llv => Some(Self::Fixed(4)),
            VLoadOp::Ldv => Some(Self::Fixed(8)),
            VLoadOp::Lqv => Some(Self::Row),
            _ => None,
        }
    }

    #[inline(always)]
    fn of_store(op: VStoreOp) -> Option<Self> {
        match op {
            VStoreOp::Ssv => Some(Self::Fixed(2)),
            VStoreOp::Slv => Some(Self::Fixed(4)),
            VStoreOp::Sdv => Some(Self::Fixed(8)),
            VStoreOp::Sqv => Some(Self::Row),
            _ => None,
        }
    }
}

/// The DMEM address and byte length of a contiguous transfer that moves only
/// whole aligned halfwords between whole lanes. `None` leaves the instruction
/// to the byte-by-byte path, which covers every case.
#[inline(always)]
fn halfword_transfer(
    len: Option<TransferLen>,
    e: u8,
    base_val: u32,
    off: i16,
) -> Option<(u32, usize)> {
    let len = len?;
    let scale = match len {
        TransferLen::Fixed(bytes) => bytes as i32,
        TransferLen::Row => 16,
    };
    let addr = base_val.wrapping_add((i32::from(off) * scale) as u32);
    if (addr | u32::from(e)) & 1 != 0 {
        return None;
    }
    let bytes = match len {
        TransferLen::Fixed(bytes) => bytes,
        TransferLen::Row => 16 - (addr & 0xF) as usize,
    };
    Some((addr, bytes))
}

/// Convert an 8-lane big-endian vector register into its 16-byte image (lane
/// 0 is the high halfword → bytes 0,1; lane 1 → bytes 2,3; …). This is the
/// ONE place the lane↔byte mapping is defined, so loads/stores and MFC2 all
/// agree.
#[inline]
fn vec_to_bytes(v: &Vec8) -> [u8; 16] {
    let mut b = [0u8; 16];
    for (i, &lane) in v.iter().enumerate() {
        let u = lane as u16;
        b[i * 2] = (u >> 8) as u8;
        b[i * 2 + 1] = u as u8;
    }
    b
}

/// Inverse of [`vec_to_bytes`].
#[inline]
fn bytes_to_vec(b: &[u8; 16]) -> Vec8 {
    let mut v = [0i16; LANES];
    for (i, lane) in v.iter_mut().enumerate() {
        *lane = (((b[i * 2] as u16) << 8) | b[i * 2 + 1] as u16) as i16;
    }
    v
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[test]
    fn steady_state_dma_rows_and_ranges_reuse_storage() {
        let mut storage = [0u8; 4096];
        let mut machine = RspMachine::new(&mut storage);
        machine.write_cp0(8, 2048);
        machine.write_cp0(9, 2056);
        let mut ranges = Vec::with_capacity(4);
        let mut previous = None;
        for task in 0..=128u8 {
            ranges.clear();
            ranges.extend([512..1024, 0..256, 128..512, 1536..2048]);
            let allocation = ranges.as_ptr();
            machine.set_dma_rdram_ranges(ranges);
            assert_eq!(machine.dma_rdram_ranges.as_ptr(), allocation);
            assert_eq!(machine.dma_rdram_ranges, [0..1024, 1536..2048]);

            let epoch = machine.rdram_read_epoch;
            machine.dmem.as_bytes_mut()[..1024].fill(task + 1);
            machine.set_dma_dram(0);
            machine.set_dma_mem(0);
            machine.dma_write(31 | (31 << 12));
            let mut history = machine.take_deferred_dpc_history();
            let BeforeImages { rows, bytes } = &history.before_images;
            let buffers = (
                rows.as_ptr(),
                rows.capacity(),
                bytes.as_ptr(),
                bytes.capacity(),
            );
            if let Some(expected) = previous.replace(buffers) {
                assert_eq!(buffers, expected);
            }
            assert_eq!((rows.len(), bytes.len()), (32, 1024));
            let mut before = [0; 1024];
            history
                .copy_storage_at(epoch, machine.rdram, 0, &mut before)
                .unwrap();
            assert_eq!(before, [task; 1024]);
            assert_eq!(machine.rdram[..1024], [task + 1; 1024]);
            machine.dp_submissions = history.take_submissions();
            machine.dma_journal.clear();
            ranges = std::mem::take(&mut machine.dma_rdram_ranges);
        }
    }

    #[test]
    fn temporal_storage_keeps_live_histories_separate_and_discards_spikes() {
        let mut storage = [0x55; 256];
        let mut machine = RspMachine::new(&mut storage);
        let epoch = machine.rdram_read_epoch;
        machine.write_cp0(8, 128);
        machine.write_cp0(9, 136);
        machine.dma_write(7);
        let saved = machine.snapshot_state();
        let first = machine.take_deferred_dpc_history();
        machine.restore_state(saved);
        let restored = machine.take_deferred_dpc_history();
        assert_eq!(first, restored);
        assert_ne!(
            first.before_images.bytes.as_ptr(),
            restored.before_images.bytes.as_ptr()
        );
        let mut out = [0; 8];
        first
            .copy_storage_at(epoch, machine.rdram, 0, &mut out)
            .unwrap();
        assert_eq!(out, [0x55; 8]);
        assert_eq!(machine.take_deferred_dpc_history().before_image_count(), 0);
        let mut large = BeforeImages::default();
        large.record(epoch, 0, &[1; 8]).unwrap();
        large.bytes.reserve(BeforeImages::MAX_CACHED_BYTES);
        drop(large);
        let cached = BEFORE_IMAGE_STORAGE.take();
        assert_eq!((cached.0.capacity(), cached.1.capacity()), (0, 0));
    }
}
