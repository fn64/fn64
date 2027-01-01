//! Pure deterministic admission of cold boot stage-2 self-materialized images.
//!
//! Some ROMs ship a small bare-metal IPL3 `boot` stub (commonly loaded at
//! `0x8020_0400` or `0x8030_0000`, or a resident decompression preamble at
//! `0x8000_0400`) that unpacks or PI-DMAs the real resident program into a
//! direct-mapped KSEG0 RDRAM region outside resident `boot`, flushes caches,
//! and transfers control to it via `jalr`, `jr`, `jal`, or `j`.
//!
//! This module proves the materialized stage-2 image purely from normalized
//! ROM bytes with zero external capture receipts and zero runtime shortcuts:
//! - Runs only when `boot`'s own authority CFG already contains an outgoing
//!   transfer targeting a 4-byte-aligned KSEG0 address outside `boot`.
//! - Tracks byte-level initialized RDRAM (`IplBootGlobals::cold`, the IPL3
//!   `boot` image, optional CIC-6105 RSP writeback, and initialized CPU/PI
//!   writes) plus per-register initializedness taint (failing closed whenever
//!   uninitialized memory or registers reach addresses, branch/jump targets,
//!   MMIO stores, or any materialized output byte), backed by two contrasting
//!   runs with bitwise-complement uninitialized fills (`0x55` vs `0xaa`).
//! - Emulates synchronous read-only cartridge `PI_WR_LEN` transfers using
//!   `fn64_runtime::PiBlocks` transfer geometry and `PI_DRAM_ADDR`/`PI_CART_ADDR`
//!   latch progression under strict cumulative DMA byte and transfer caps,
//!   failing closed on `PI_RD_LEN`, cartridge stores, VI polling, or unmodeled
//!   MMIO reads.
//! - Both runs must reach the exact same `transfer_pc` and `target_va` inside
//!   a newly written, fully initialized contiguous RDRAM span with
//!   byte-for-byte identical bytes and without fetching any modified `boot`
//!   instruction word.
//! - Admits the proven image as a live-SHA-256-verified, write-watched
//!   [`EvaluatedOverlayV1`] via
//!   [`MaterializationEvaluatorV1::BootStage2SelfMaterializeV1`].

use super::rnc1_loader::compute_single_blob_text_end;
use super::EvaluatedOverlayV1;
use crate::{
    banks::{
        validate_static_boot_tail_trim, BootRomSpan, OverlaySlice, BOOT_BANK,
        BOOT_COPY_ROM_START, BOOT_COPY_SIZE,
    },
    cfg::{BlockTerminator, WordClass},
    facts::{
        Fact, FactDb, MaterializationEvaluatorV1, MaterializedImageSourceV1, ProofState,
        RomAddressSpace,
    },
    hardware_address::direct_mapped_physical_span,
    materialized_image::{evaluate_materialized_image_v1, MaterializedImageLimitsV1},
    resolve::{build_cfg_value_set_closed, IndirectProofState},
    snapshot::derive_boot_authority_roots,
    NormalizedRom,
};
use fn64_cpu_runtime::{
    decode, set_read_observer, set_write_observer, AlignedDirectWordAddress, BankId, BlockExit,
    CartridgeReadOutcome, CartridgeStoreOutcome, CartridgeWordPort, DynamicMappedUnitCatalogV1,
    ExecutionKey, GuestPc, GuestReadEvent, GuestWriteEvent, Instruction, InstructionBudget,
    MemoryPort, MmioOutcome, MmioPort, Rdram, ReadObserver, RecompContext, TlbEntryRaw,
    WriteObserver, WriterChannel, RDRAM_LEN,
};
use fn64_runtime::pi_blocks::PiBlocks;
use fn64_runtime::{Ipl3Build, IplBootGlobals, TvType};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

const MIN_KUSEG_VA: u32 = 0x0000_1000;
const RDRAM_KSEG0_START: u32 = 0x8000_0000;
const RDRAM_KSEG0_END: u32 = 0x8080_0000;
const KSEG2_START: u32 = 0xc000_0000;
const TLB_PAGE_BYTES: u32 = 0x1000;
const TLB_PAGE_MASK_BITS: u32 = 0x01ff_e000;
const TLB_ENTRY_LO_GLOBAL: u32 = 1 << 0;
const TLB_ENTRY_LO_VALID: u32 = 1 << 1;
const SUPPORTED_PAGE_MASKS: [u32; 7] = [
    0,
    0x0000_6000,
    0x0001_e000,
    0x0007_e000,
    0x001f_e000,
    0x007f_e000,
    0x01ff_e000,
];
const MAX_STAGE2_BOOT_INSNS: u64 = 80_000_000;
const MAX_STAGE2_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_STAGE2_DMA_TRANSFERS: u32 = 4_096;
const MAX_STAGE2_DMA_BYTES: u64 = 16 * 1024 * 1024;
const PI_ROM_WINDOW: std::ops::Range<u32> = 0x1000_0000..0x1fc0_0000;
const BOOT_INITIAL_COP0_STATUS: u32 = 0x3400_0000;
const SENTINEL_RETURN_PC: u32 = 0x807f_fffc;
const FULL_INIT_MASK: u64 = u64::MAX;
const FGR_LO: u8 = 0b01;
const FGR_HI: u8 = 0b10;
const FGR_BOTH: u8 = FGR_LO | FGR_HI;
const COP0_STATUS_FR: u32 = 1 << 26;

fn decode_cart_rom_transfer(cart_addr: u32, len: u32) -> Option<u32> {
    if !PI_ROM_WINDOW.contains(&cart_addr) {
        return None;
    }
    let end = cart_addr.checked_add(len)?;
    (end <= PI_ROM_WINDOW.end).then_some(cart_addr - PI_ROM_WINDOW.start)
}

/// Result of bounded cold `boot` stage-2 self-materialization admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootStage2AdmissionV1 {
    pub stages: Vec<EvaluatedOverlayV1>,
    pub boot_trim_va_end: Option<u32>,
}

impl BootStage2AdmissionV1 {
    pub fn empty() -> Self {
        Self {
            stages: Vec::new(),
            boot_trim_va_end: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BootStage2SelfMaterializeParams {
    pub(crate) boot_va_start: u32,
    pub(crate) boot_va_end: u32,
    pub(crate) entry_pc: u32,
    pub(crate) transfer_pc: u32,
    pub(crate) target_va: u32,
    pub(crate) output_va_start: u32,
    pub(crate) output_va_end: u32,
    pub(crate) output_phys_start: Option<u32>,
}

struct Stage2ThreadState {
    written_mask: Vec<u8>,
    init_mask: Vec<u8>,
    pif_ram: [u32; 16],
    pi_dram_addr: u32,
    pi_cart_addr: u32,
    pending_pi_dma: Option<(u32, u32, u32)>,
    step_store_value_init: bool,
    step_read_uninit: bool,
    active: bool,
    violation: bool,
}

impl Stage2ThreadState {
    fn mark_init_range(&mut self, phys_start: u32, len: u32, initialized: bool) -> bool {
        let Some(end) = phys_start.checked_add(len) else {
            self.violation = true;
            return false;
        };
        if end as usize > RDRAM_LEN {
            self.violation = true;
            return false;
        }
        for byte_idx in phys_start as usize..end as usize {
            let slot = &mut self.init_mask[byte_idx >> 3];
            let bit = 1u8 << (byte_idx & 7);
            if initialized {
                *slot |= bit;
            } else {
                *slot &= !bit;
            }
        }
        true
    }

    fn mark_written_range(&mut self, phys_start: u32, len: u32, initialized: bool) -> bool {
        let Some(end) = phys_start.checked_add(len) else {
            self.violation = true;
            return false;
        };
        if end as usize > RDRAM_LEN {
            self.violation = true;
            return false;
        }
        for byte_idx in phys_start as usize..end as usize {
            let bit = 1u8 << (byte_idx & 7);
            self.written_mask[byte_idx >> 3] |= bit;
            if initialized {
                self.init_mask[byte_idx >> 3] |= bit;
            } else {
                self.init_mask[byte_idx >> 3] &= !bit;
            }
        }
        true
    }

    fn range_all_initialized(&self, phys_start: u32, len: u32) -> bool {
        let Some(end) = phys_start.checked_add(len) else {
            return false;
        };
        if end as usize > RDRAM_LEN {
            return false;
        }
        (phys_start as usize..end as usize).all(|byte_idx| byte_bit(&self.init_mask, byte_idx))
    }

    fn word_was_written(&self, pa: u32) -> bool {
        for byte_off in 0..4usize {
            let idx = (pa as usize).saturating_add(byte_off);
            if byte_bit(&self.written_mask, idx) {
                return true;
            }
        }
        false
    }
}

thread_local! {
    static STAGE2_STATE: RefCell<Option<Stage2ThreadState>> = const { RefCell::new(None) };
}

fn stage2_observe_read(event: GuestReadEvent) {
    STAGE2_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(state) = borrow.as_mut() else {
            return;
        };
        if !state.active {
            return;
        }
        if !state.range_all_initialized(event.physical_offset, event.len) {
            state.step_read_uninit = true;
        }
    });
}

fn stage2_observe_write(event: GuestWriteEvent) {
    STAGE2_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(state) = borrow.as_mut() else {
            return;
        };
        if !state.active {
            return;
        }
        if event.channel() != WriterChannel::CpuInstructionStore {
            state.violation = true;
            return;
        }
        let (off, width) = event.range();
        let initialized = state.step_store_value_init;
        state.mark_written_range(off, width, initialized);
    });
}

struct Stage2StateGuard {
    prev_read: Option<ReadObserver>,
    prev_write: Option<WriteObserver>,
}

impl Stage2StateGuard {
    fn install(state: Stage2ThreadState) -> Option<Self> {
        let ok = STAGE2_STATE.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_some() {
                return false;
            }
            *slot = Some(state);
            true
        });
        if !ok {
            return None;
        }
        Some(Self {
            prev_read: set_read_observer(Some(stage2_observe_read)),
            prev_write: set_write_observer(Some(stage2_observe_write)),
        })
    }

    fn set_active(&self, active: bool) {
        STAGE2_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.active = active;
            }
        });
    }

    fn prepare_step(&self, store_value_init: bool) {
        STAGE2_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.step_store_value_init = store_value_init;
                state.step_read_uninit = false;
            }
        });
    }

    fn step_read_uninit(&self) -> bool {
        STAGE2_STATE.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_none_or(|state| state.step_read_uninit)
        })
    }

    fn word_was_written(&self, pa: u32) -> bool {
        STAGE2_STATE.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_none_or(|state| state.word_was_written(pa))
        })
    }

    fn take_pending_dma(&self) -> Option<(u32, u32, u32)> {
        STAGE2_STATE.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .and_then(|state| state.pending_pi_dma.take())
        })
    }

    fn record_dma_written(&self, dram_pa: u32, len: u32) -> bool {
        STAGE2_STATE.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .is_some_and(|state| state.mark_written_range(dram_pa, len, true))
        })
    }

    fn update_pi_latches(&self, dram: u32, cart: u32) {
        STAGE2_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.pi_dram_addr = dram;
                state.pi_cart_addr = cart;
            }
        });
    }

    fn had_violation(&self) -> bool {
        STAGE2_STATE.with(|cell| cell.borrow().as_ref().is_none_or(|s| s.violation))
    }

    fn finish(&self) -> (bool, Vec<u8>, Vec<u8>) {
        STAGE2_STATE.with(|cell| match cell.borrow_mut().as_mut() {
            Some(state) => {
                state.active = false;
                (
                    state.violation,
                    state.written_mask.clone(),
                    state.init_mask.clone(),
                )
            }
            None => (true, Vec::new(), Vec::new()),
        })
    }
}

impl Drop for Stage2StateGuard {
    fn drop(&mut self) {
        set_read_observer(self.prev_read);
        set_write_observer(self.prev_write);
        STAGE2_STATE.with(|cell| *cell.borrow_mut() = None);
    }
}

fn canonical_direct_kseg_low(vaddr: u64) -> Option<u32> {
    let low = vaddr as u32;
    let sign_extended = i64::from(low as i32) as u64;
    if vaddr != sign_extended {
        return None;
    }
    if (0x8000_0000..0xc000_0000).contains(&low) {
        Some(low)
    } else {
        None
    }
}

fn is_stage2_mmio_phys(phys: u32) -> bool {
    (0x03f0_0000..=0x03f0_0024).contains(&phys)
        || (0x0404_0000..0x0408_0008).contains(&phys)
        || (0x0410_0000..0x0410_0020).contains(&phys)
        || (0x0430_0000..0x0430_0010).contains(&phys)
        || (0x0440_0000..0x0440_0038).contains(&phys)
        || (0x0450_0000..0x0450_0018).contains(&phys)
        || (0x0460_0000..0x0460_0038).contains(&phys)
        || (0x0470_0000..0x0470_0020).contains(&phys)
        || (0x0480_0000..0x0480_001c).contains(&phys)
        || (0x1fc0_07c0..0x1fc0_0800).contains(&phys)
}

struct Stage2MmioPort;

impl MmioPort for Stage2MmioPort {
    fn read_w(&mut self, vaddr: u64) -> MmioOutcome<u32> {
        let Some(low) = canonical_direct_kseg_low(vaddr) else {
            return MmioOutcome::NotMmio;
        };
        let phys = low & 0x1fff_ffff;
        if !is_stage2_mmio_phys(phys) {
            return MmioOutcome::NotMmio;
        }
        STAGE2_STATE.with(|cell| {
            let borrow = cell.borrow();
            let Some(state) = borrow.as_ref() else {
                return MmioOutcome::Fault { addr: vaddr };
            };
            if (0x1fc0_07c0..0x1fc0_0800).contains(&phys) {
                let idx = ((phys - 0x1fc0_07c0) >> 2) as usize;
                return MmioOutcome::Handled(state.pif_ram[idx]);
            }
            match phys {
                0x03f0_0000..=0x03f0_0024 => MmioOutcome::Handled(0),
                0x0460_0000 => MmioOutcome::Handled(state.pi_dram_addr),
                0x0460_0004 => MmioOutcome::Handled(state.pi_cart_addr),
                0x0460_000c => MmioOutcome::Handled(0),
                0x0460_0010 => {
                    // Report PI DMA busy while a pending transfer has not yet
                    // flushed at the instruction-unit boundary, then idle.
                    let status = if state.pending_pi_dma.is_some() { 1 } else { 0 };
                    MmioOutcome::Handled(status)
                }
                0x0460_0014..=0x0460_0034 => MmioOutcome::Handled(0),
                0x0480_0018 => MmioOutcome::Handled(0), // SI_STATUS idle
                0x0404_0010 => MmioOutcome::Handled(1), // SP_STATUS halted
                0x0404_0014..=0x0404_001c => MmioOutcome::Handled(0), // SP_DMA_FULL/BUSY/SEMA
                0x0410_0000..=0x0410_000c => MmioOutcome::Handled(0), // DPC reset/idle
                0x0430_0004 => MmioOutcome::Handled(0x0202_0102), // MI_VERSION
                0x0430_0008 | 0x0430_000c => MmioOutcome::Handled(0), // MI_INTR / MASK
                0x0450_000c => MmioOutcome::Handled(0), // AI_STATUS idle
                _ => MmioOutcome::Fault { addr: vaddr },
            }
        })
    }

    fn write_w(&mut self, vaddr: u64, value: u32) -> MmioOutcome<()> {
        let Some(low) = canonical_direct_kseg_low(vaddr) else {
            return MmioOutcome::NotMmio;
        };
        let phys = low & 0x1fff_ffff;
        if (0x1000_0000..0x1fc0_0000).contains(&phys) {
            STAGE2_STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    state.violation = true;
                }
            });
            return MmioOutcome::Fault { addr: vaddr };
        }
        if !is_stage2_mmio_phys(phys) {
            return MmioOutcome::NotMmio;
        }
        STAGE2_STATE.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(state) = borrow.as_mut() else {
                return MmioOutcome::Fault { addr: vaddr };
            };
            if !state.step_store_value_init {
                state.violation = true;
                return MmioOutcome::Fault { addr: vaddr };
            }
            if (0x1fc0_07c0..0x1fc0_0800).contains(&phys) {
                let idx = ((phys - 0x1fc0_07c0) >> 2) as usize;
                state.pif_ram[idx] = value;
                return MmioOutcome::Handled(());
            }
            match phys {
                0x0460_0000 => {
                    state.pi_dram_addr = value & 0x00ff_fffe;
                    MmioOutcome::Handled(())
                }
                0x0460_0004 => {
                    state.pi_cart_addr = value & 0xffff_fffe;
                    MmioOutcome::Handled(())
                }
                0x0460_000c => {
                    if state.pending_pi_dma.is_some() {
                        state.violation = true;
                        return MmioOutcome::Fault { addr: vaddr };
                    }
                    let len = (value & 0x00ff_ffff) + 1;
                    state.pending_pi_dma = Some((state.pi_dram_addr, state.pi_cart_addr, len));
                    MmioOutcome::Handled(())
                }
                0x0460_0008 => {
                    // RDRAM-to-cartridge DMA is not permitted in cold boot stage-2.
                    state.violation = true;
                    MmioOutcome::Fault { addr: vaddr }
                }
                _ => MmioOutcome::Handled(()),
            }
        })
    }
}

struct Stage2CartridgePort<'a> {
    rom_bytes: &'a [u8],
}

impl CartridgeWordPort for Stage2CartridgePort<'_> {
    fn read_w(&mut self, address: AlignedDirectWordAddress) -> CartridgeReadOutcome {
        let low = address.get() as u32;
        if !((0x9000_0000..0x9fc0_0000).contains(&low)
            || (0xb000_0000..0xbfc0_0000).contains(&low))
        {
            return CartridgeReadOutcome::NotCartridge;
        }
        let rom_offset = ((low & 0x1fff_ffff) - 0x1000_0000) as usize;
        match read_u32_be(self.rom_bytes, rom_offset) {
            Some(word) => CartridgeReadOutcome::Handled(word),
            None => CartridgeReadOutcome::Fault,
        }
    }

    fn classify_store_w(&mut self, address: AlignedDirectWordAddress) -> CartridgeStoreOutcome {
        let low = address.get() as u32;
        if (0x9000_0000..0x9fc0_0000).contains(&low) || (0xb000_0000..0xbfc0_0000).contains(&low) {
            CartridgeStoreOutcome::ReadOnlyFault
        } else {
            CartridgeStoreOutcome::NotCartridge
        }
    }
}

fn byte_bit(mask: &[u8], pa: usize) -> bool {
    mask.get(pa >> 3)
        .is_some_and(|&byte| (byte & (1u8 << (pa & 7))) != 0)
}

#[inline]
fn sign_extend_valid_32(low32_valid: u64) -> u64 {
    let low = low32_valid & 0xffff_ffff;
    if (low & (1u64 << 31)) != 0 {
        low | 0xffff_ffff_0000_0000
    } else {
        low
    }
}

#[derive(Clone, Copy)]
struct Stage2RegTaint {
    /// Per-bit initializedness for each 64-bit GPR (`1` = provably independent
    /// of any uninitialized register or RDRAM byte).
    gpr: [u64; 32],
    hi: bool,
    lo: bool,
    /// Per-physical-FGR low/high 32-bit word initializedness (`FGR_LO` | `FGR_HI`).
    fgr: [u8; 32],
    fp_cond: bool,
    /// Per-register COP0 TLB initializedness.
    cop0_index_init: bool,
    cop0_entry_lo0_init: bool,
    cop0_entry_lo1_init: bool,
    /// Boot-entry `PageMask` starts at `0` per `docs/HARDWARE-AMBIGUITY.md` #17,
    /// matching `RecompContext::new()` and `boot_tlb_alias`.
    cop0_page_mask_init: bool,
    cop0_entry_hi_init: bool,
    cop0_status_init: bool,
    /// Validity of the COP0 write-latch backing unimplemented COP0 register reads
    /// (regs 7, 21..=25, 31; `cop0.rs:111,182`).
    cop0_write_latch_init: bool,
    /// Validity of FCSR (FCR31) exception/cause/flag bits outside the condition bit.
    fcsr_flags_init: bool,
    /// Bitmask of GPRs holding an unmodified copy of cold-reset uninitialized
    /// `EntryHi` (from `mfc0 rt, EntryHi`). Any use other than restoring
    /// `EntryHi` via `mtc0 rt, EntryHi` still fails closed as uninitialized.
    entry_hi_saved_mask: u32,
    /// Which of the 32 VR4300 TLB entries were explicitly written via clean `tlbwi`.
    tlb_slot_written: [bool; 32],
    /// Whether the `PageMask` latched by `tlbwi` into each TLB slot was initialized.
    tlb_slot_page_mask_init: [bool; 32],
}

impl Stage2RegTaint {
    fn new() -> Self {
        let mut gpr = [0u64; 32];
        gpr[0] = FULL_INIT_MASK;
        gpr[31] = FULL_INIT_MASK;
        Self {
            gpr,
            hi: false,
            lo: false,
            fgr: [0u8; 32],
            fp_cond: false,
            cop0_index_init: false,
            cop0_entry_lo0_init: false,
            cop0_entry_lo1_init: false,
            cop0_page_mask_init: true,
            cop0_entry_hi_init: false,
            cop0_status_init: true,
            cop0_write_latch_init: true,
            fcsr_flags_init: true,
            entry_hi_saved_mask: 0,
            tlb_slot_written: [false; 32],
            tlb_slot_page_mask_init: [false; 32],
        }
    }

    #[inline]
    fn gpr_bits(&self, r: u8) -> u64 {
        if r == 0 {
            FULL_INIT_MASK
        } else {
            self.gpr[r as usize]
        }
    }

    #[inline]
    fn gpr_init(&self, r: u8) -> bool {
        self.gpr_bits(r) == FULL_INIT_MASK
    }

    #[inline]
    fn set_gpr_bits(&mut self, r: u8, bits: u64) {
        if r != 0 {
            self.gpr[r as usize] = bits;
            self.entry_hi_saved_mask &= !(1u32 << r);
        }
    }

    #[inline]
    fn set_gpr(&mut self, r: u8, init: bool) {
        self.set_gpr_bits(r, if init { FULL_INIT_MASK } else { 0 });
    }

    #[inline]
    fn fgr_word_slot(idx: u8, fr: bool) -> (usize, u8) {
        if fr {
            (idx as usize, FGR_LO)
        } else {
            (
                (idx & !1) as usize,
                if (idx & 1) == 0 { FGR_LO } else { FGR_HI },
            )
        }
    }

    #[inline]
    fn fgr_double_slot(idx: u8, fr: bool) -> usize {
        if fr {
            idx as usize
        } else {
            (idx & !1) as usize
        }
    }

    fn fgr_word_init(&self, idx: u8, fr: bool) -> bool {
        let (slot, bit) = Self::fgr_word_slot(idx, fr);
        (self.fgr[slot] & bit) == bit
    }

    fn set_fgr_word(&mut self, idx: u8, fr: bool, init: bool) {
        let (slot, bit) = Self::fgr_word_slot(idx, fr);
        if init {
            self.fgr[slot] |= bit;
        } else {
            self.fgr[slot] &= !bit;
        }
    }

    fn fgr_double_init(&self, idx: u8, fr: bool) -> bool {
        let slot = Self::fgr_double_slot(idx, fr);
        (self.fgr[slot] & FGR_BOTH) == FGR_BOTH
    }

    fn set_fgr_double(&mut self, idx: u8, fr: bool, init: bool) {
        let slot = Self::fgr_double_slot(idx, fr);
        self.fgr[slot] = if init { FGR_BOTH } else { 0 };
    }

    /// Single/W arithmetic `fs` reads `source_word(fs, fr)` = low word of
    /// physical `even_under_fr0(fs)` (`runtime/fpu_ops.rs::fs_bits`).
    fn fgr_fs_word_init(&self, fs: u8, fr: bool) -> bool {
        let slot = Self::fgr_double_slot(fs, fr);
        (self.fgr[slot] & FGR_LO) == FGR_LO
    }

    /// Single/W arithmetic `ft` reads `physical_word(ft)` = low word of
    /// physical `fgr[ft]` in both FR=0 and FR=1 (`runtime/fpu_ops.rs::ft_bits`).
    fn fgr_ft_word_init(&self, ft: u8) -> bool {
        (self.fgr[ft as usize] & FGR_LO) == FGR_LO
    }

    /// Single/W arithmetic `fd` writes `set_doubleword(fd, bits.into())` into
    /// physical `fgr[fd]`, clearing the high word to deterministic 0 in both
    /// FR modes (`runtime/fpu_ops.rs::set_fd_bits`).
    fn set_fgr_fd_word(&mut self, fd: u8, init: bool) {
        self.fgr[fd as usize] = if init { FGR_BOTH } else { FGR_HI };
    }

    /// Double/L arithmetic `fs` reads full 64-bit `even_under_fr0(fs)`
    /// (`runtime/fpu_ops.rs::fs_d_bits`).
    fn fgr_fs_double_init(&self, fs: u8, fr: bool) -> bool {
        let slot = Self::fgr_double_slot(fs, fr);
        (self.fgr[slot] & FGR_BOTH) == FGR_BOTH
    }

    /// Double/L arithmetic `ft` reads full 64-bit physical `fgr[ft]`
    /// (`runtime/fpu_ops.rs::d_bits`).
    fn fgr_ft_double_init(&self, ft: u8) -> bool {
        (self.fgr[ft as usize] & FGR_BOTH) == FGR_BOTH
    }

    /// Double/L arithmetic `fd` writes full 64-bit physical `fgr[fd]`
    /// (`runtime/fpu_ops.rs::set_d_bits`).
    fn set_fgr_fd_double(&mut self, fd: u8, init: bool) {
        self.fgr[fd as usize] = if init { FGR_BOTH } else { 0 };
    }

    fn store_value_init(&self, insn: Instruction, fr: bool) -> bool {
        match insn {
            Instruction::Sb { rt, .. } => (self.gpr_bits(rt) & 0xff) == 0xff,
            Instruction::Sh { rt, .. } => (self.gpr_bits(rt) & 0xffff) == 0xffff,
            Instruction::Sw { rt, .. } => (self.gpr_bits(rt) & 0xffff_ffff) == 0xffff_ffff,
            Instruction::Sd { rt, .. }
            | Instruction::Swl { rt, .. }
            | Instruction::Swr { rt, .. }
            | Instruction::Sdl { rt, .. }
            | Instruction::Sdr { rt, .. }
            | Instruction::Sc { rt, .. }
            | Instruction::Scd { rt, .. } => self.gpr_init(rt),
            Instruction::Swc1 { ft, .. } => self.fgr_word_init(ft, fr),
            Instruction::Sdc1 { ft, .. } => self.fgr_double_init(ft, fr),
            _ => true,
        }
    }

    fn step_insn(
        &mut self,
        insn: Instruction,
        ctx_before: &RecompContext,
        read_uninit: bool,
    ) -> Result<(), &'static str> {
        let load_init = !read_uninit;
        let fr = (ctx_before.cop0_status & COP0_STATUS_FR) != 0;
        match insn {
            Instruction::Nop | Instruction::Sync => {}
            Instruction::Lui { rt, .. } => self.set_gpr(rt, true),
            Instruction::Addi { rt, rs, .. }
            | Instruction::Addiu { rt, rs, .. }
            | Instruction::Daddi { rt, rs, .. }
            | Instruction::Daddiu { rt, rs, .. }
            | Instruction::Slti { rt, rs, .. }
            | Instruction::Sltiu { rt, rs, .. } => {
                self.set_gpr(rt, self.gpr_init(rs));
            }
            Instruction::Andi { rt, rs, imm } => {
                self.set_gpr_bits(rt, self.gpr_bits(rs) | !u64::from(imm));
            }
            Instruction::Ori { rt, rs, imm } => {
                self.set_gpr_bits(rt, self.gpr_bits(rs) | u64::from(imm));
            }
            Instruction::Xori { rt, rs, .. } => {
                self.set_gpr_bits(rt, self.gpr_bits(rs));
            }
            Instruction::Add { rd, rs, rt }
            | Instruction::Addu { rd, rs, rt }
            | Instruction::Dadd { rd, rs, rt }
            | Instruction::Daddu { rd, rs, rt } => {
                self.set_gpr(rd, self.gpr_init(rs) && self.gpr_init(rt));
            }
            Instruction::And { rd, rs, rt } => {
                let v_rs = self.gpr_bits(rs);
                let v_rt = self.gpr_bits(rt);
                let x_rs = ctx_before.r(rs);
                let x_rt = ctx_before.r(rt);
                self.set_gpr_bits(rd, (v_rs & v_rt) | (v_rs & !x_rs) | (v_rt & !x_rt));
            }
            Instruction::Or { rd, rs, rt } | Instruction::Nor { rd, rs, rt } => {
                let v_rs = self.gpr_bits(rs);
                let v_rt = self.gpr_bits(rt);
                let x_rs = ctx_before.r(rs);
                let x_rt = ctx_before.r(rt);
                self.set_gpr_bits(rd, (v_rs & v_rt) | (v_rs & x_rs) | (v_rt & x_rt));
            }
            Instruction::Xor { rd, rs, rt } => {
                let out = if rs == rt {
                    FULL_INIT_MASK
                } else {
                    self.gpr_bits(rs) & self.gpr_bits(rt)
                };
                self.set_gpr_bits(rd, out);
            }
            Instruction::Sub { rd, rs, rt }
            | Instruction::Subu { rd, rs, rt }
            | Instruction::Dsub { rd, rs, rt }
            | Instruction::Dsubu { rd, rs, rt }
            | Instruction::Slt { rd, rs, rt }
            | Instruction::Sltu { rd, rs, rt } => {
                self.set_gpr(rd, rs == rt || (self.gpr_init(rs) && self.gpr_init(rt)));
            }
            Instruction::Sll { rd, rt, sa } => {
                let sa = u32::from(sa & 31);
                let fill = if sa == 0 { 0 } else { (1u64 << sa) - 1 };
                self.set_gpr_bits(rd, sign_extend_valid_32((self.gpr_bits(rt) << sa) | fill));
            }
            Instruction::Srl { rd, rt, sa } => {
                let sa = u32::from(sa & 31);
                let fill = if sa == 0 {
                    0
                } else {
                    (!0u64 << (32 - sa)) & 0xffff_ffff
                };
                self.set_gpr_bits(
                    rd,
                    sign_extend_valid_32(((self.gpr_bits(rt) & 0xffff_ffff) >> sa) | fill),
                );
            }
            Instruction::Sra { rd, rt, sa } => {
                let sa = u32::from(sa & 31);
                let v_rt = self.gpr_bits(rt);
                let fill = if sa == 0 || (v_rt & (1u64 << 31)) == 0 {
                    0
                } else {
                    (!0u64 << (32 - sa)) & 0xffff_ffff
                };
                self.set_gpr_bits(rd, sign_extend_valid_32(((v_rt & 0xffff_ffff) >> sa) | fill));
            }
            Instruction::Dsll { rd, rt, sa } | Instruction::Dsll32 { rd, rt, sa } => {
                let base = if matches!(insn, Instruction::Dsll32 { .. }) {
                    32u32
                } else {
                    0u32
                };
                let sa = base + u32::from(sa & 31);
                let fill = if sa == 0 { 0 } else { (1u64 << sa) - 1 };
                self.set_gpr_bits(rd, (self.gpr_bits(rt) << sa) | fill);
            }
            Instruction::Dsrl { rd, rt, sa } | Instruction::Dsrl32 { rd, rt, sa } => {
                let base = if matches!(insn, Instruction::Dsrl32 { .. }) {
                    32u32
                } else {
                    0u32
                };
                let sa = base + u32::from(sa & 31);
                let fill = if sa == 0 { 0 } else { !0u64 << (64 - sa) };
                self.set_gpr_bits(rd, (self.gpr_bits(rt) >> sa) | fill);
            }
            Instruction::Dsra { rd, rt, sa } | Instruction::Dsra32 { rd, rt, sa } => {
                let base = if matches!(insn, Instruction::Dsra32 { .. }) {
                    32u32
                } else {
                    0u32
                };
                let sa = base + u32::from(sa & 31);
                let v_rt = self.gpr_bits(rt);
                let fill = if sa == 0 || (v_rt & (1u64 << 63)) == 0 {
                    0
                } else {
                    !0u64 << (64 - sa)
                };
                self.set_gpr_bits(rd, (v_rt >> sa) | fill);
            }
            Instruction::Sllv { rd, rt, rs } => {
                if (self.gpr_bits(rs) & 0x1f) == 0x1f {
                    let sa = (ctx_before.r(rs) & 31) as u32;
                    let fill = if sa == 0 { 0 } else { (1u64 << sa) - 1 };
                    self.set_gpr_bits(rd, sign_extend_valid_32((self.gpr_bits(rt) << sa) | fill));
                } else {
                    self.set_gpr(rd, false);
                }
            }
            Instruction::Srlv { rd, rt, rs } => {
                if (self.gpr_bits(rs) & 0x1f) == 0x1f {
                    let sa = (ctx_before.r(rs) & 31) as u32;
                    let fill = if sa == 0 {
                        0
                    } else {
                        (!0u64 << (32 - sa)) & 0xffff_ffff
                    };
                    self.set_gpr_bits(
                        rd,
                        sign_extend_valid_32(((self.gpr_bits(rt) & 0xffff_ffff) >> sa) | fill),
                    );
                } else {
                    self.set_gpr(rd, false);
                }
            }
            Instruction::Srav { rd, rt, rs } => {
                if (self.gpr_bits(rs) & 0x1f) == 0x1f {
                    let sa = (ctx_before.r(rs) & 31) as u32;
                    let v_rt = self.gpr_bits(rt);
                    let fill = if sa == 0 || (v_rt & (1u64 << 31)) == 0 {
                        0
                    } else {
                        (!0u64 << (32 - sa)) & 0xffff_ffff
                    };
                    self.set_gpr_bits(
                        rd,
                        sign_extend_valid_32(((v_rt & 0xffff_ffff) >> sa) | fill),
                    );
                } else {
                    self.set_gpr(rd, false);
                }
            }
            Instruction::Dsllv { rd, rt, rs } => {
                if (self.gpr_bits(rs) & 0x3f) == 0x3f {
                    let sa = (ctx_before.r(rs) & 63) as u32;
                    let fill = if sa == 0 { 0 } else { (1u64 << sa) - 1 };
                    self.set_gpr_bits(rd, (self.gpr_bits(rt) << sa) | fill);
                } else {
                    self.set_gpr(rd, false);
                }
            }
            Instruction::Dsrlv { rd, rt, rs } => {
                if (self.gpr_bits(rs) & 0x3f) == 0x3f {
                    let sa = (ctx_before.r(rs) & 63) as u32;
                    let fill = if sa == 0 { 0 } else { !0u64 << (64 - sa) };
                    self.set_gpr_bits(rd, (self.gpr_bits(rt) >> sa) | fill);
                } else {
                    self.set_gpr(rd, false);
                }
            }
            Instruction::Dsrav { rd, rt, rs } => {
                if (self.gpr_bits(rs) & 0x3f) == 0x3f {
                    let sa = (ctx_before.r(rs) & 63) as u32;
                    let v_rt = self.gpr_bits(rt);
                    let fill = if sa == 0 || (v_rt & (1u64 << 63)) == 0 {
                        0
                    } else {
                        !0u64 << (64 - sa)
                    };
                    self.set_gpr_bits(rd, (v_rt >> sa) | fill);
                } else {
                    self.set_gpr(rd, false);
                }
            }
            Instruction::Mult { rs, rt }
            | Instruction::Multu { rs, rt }
            | Instruction::Div { rs, rt }
            | Instruction::Divu { rs, rt }
            | Instruction::Dmult { rs, rt }
            | Instruction::Dmultu { rs, rt }
            | Instruction::Ddiv { rs, rt }
            | Instruction::Ddivu { rs, rt } => {
                let ok = self.gpr_init(rs) && self.gpr_init(rt);
                self.hi = ok;
                self.lo = ok;
            }
            Instruction::Mfhi { rd } => self.set_gpr(rd, self.hi),
            Instruction::Mflo { rd } => self.set_gpr(rd, self.lo),
            Instruction::Mthi { rs } => self.hi = self.gpr_init(rs),
            Instruction::Mtlo { rs } => self.lo = self.gpr_init(rs),
            Instruction::Lbu { rt, base, .. } => {
                if !self.gpr_init(base) {
                    return Err("load base register uninitialized");
                }
                self.set_gpr_bits(rt, if load_init { FULL_INIT_MASK } else { !0xffu64 });
            }
            Instruction::Lhu { rt, base, .. } => {
                if !self.gpr_init(base) {
                    return Err("load base register uninitialized");
                }
                self.set_gpr_bits(rt, if load_init { FULL_INIT_MASK } else { !0xffffu64 });
            }
            Instruction::Lwu { rt, base, .. } => {
                if !self.gpr_init(base) {
                    return Err("load base register uninitialized");
                }
                self.set_gpr_bits(
                    rt,
                    if load_init {
                        FULL_INIT_MASK
                    } else {
                        !0xffff_ffffu64
                    },
                );
            }
            Instruction::Lb { rt, base, .. }
            | Instruction::Lh { rt, base, .. }
            | Instruction::Lw { rt, base, .. }
            | Instruction::Ld { rt, base, .. }
            | Instruction::Ll { rt, base, .. }
            | Instruction::Lld { rt, base, .. } => {
                if !self.gpr_init(base) {
                    return Err("load base register uninitialized");
                }
                self.set_gpr(rt, load_init);
            }
            Instruction::Lwl { rt, base, off } => {
                if !self.gpr_init(base) {
                    return Err("lwl base register uninitialized");
                }
                if rt != 0 {
                    let addr = (ctx_before.r(base).wrapping_add(i64::from(off) as u64)) as u32;
                    let rem = addr & 3;
                    let byte_mask = (0xffff_ffffu64 << (rem * 8)) & 0xffff_ffff;
                    let old_low = self.gpr_bits(rt) & 0xffff_ffff;
                    let new_low = if load_init {
                        old_low | byte_mask
                    } else {
                        old_low & !byte_mask
                    };
                    self.set_gpr_bits(rt, sign_extend_valid_32(new_low));
                }
            }
            Instruction::Lwr { rt, base, off } => {
                if !self.gpr_init(base) {
                    return Err("lwr base register uninitialized");
                }
                if rt != 0 {
                    let addr = (ctx_before.r(base).wrapping_add(i64::from(off) as u64)) as u32;
                    let rem = addr & 3;
                    if rem == 3 {
                        // Full 4-byte load sign-extends bit 31 into bits [63:32].
                        self.set_gpr(rt, load_init);
                    } else {
                        // Partial LWR preserves bits above the loaded low bytes
                        // unchanged, including all of bits [63:32] (`host.rs::merge_wr`).
                        let byte_mask = (1u64 << ((rem + 1) * 8)) - 1;
                        let old_bits = self.gpr_bits(rt);
                        let new_bits = if load_init {
                            old_bits | byte_mask
                        } else {
                            old_bits & !byte_mask
                        };
                        self.set_gpr_bits(rt, new_bits);
                    }
                }
            }
            Instruction::Ldl { rt, base, off } => {
                if !self.gpr_init(base) {
                    return Err("ldl base register uninitialized");
                }
                if rt != 0 {
                    // Match `host.rs::merge_dl`: big-endian LDL writes the top
                    // `8 - (addr & 7)` bytes of `rt`, preserving the lower bytes.
                    let addr = (ctx_before.r(base).wrapping_add(i64::from(off) as u64)) as u32;
                    let rem = addr & 7;
                    let byte_mask = FULL_INIT_MASK << (rem * 8);
                    let old_bits = self.gpr_bits(rt);
                    let new_bits = if load_init {
                        old_bits | byte_mask
                    } else {
                        old_bits & !byte_mask
                    };
                    self.set_gpr_bits(rt, new_bits);
                }
            }
            Instruction::Ldr { rt, base, off } => {
                if !self.gpr_init(base) {
                    return Err("ldr base register uninitialized");
                }
                if rt != 0 {
                    // Match `host.rs::merge_dr`: big-endian LDR writes the low
                    // `(addr & 7) + 1` bytes of `rt`, preserving the upper bytes.
                    let addr = (ctx_before.r(base).wrapping_add(i64::from(off) as u64)) as u32;
                    let rem = addr & 7;
                    let byte_mask = FULL_INIT_MASK >> (56 - rem * 8);
                    let old_bits = self.gpr_bits(rt);
                    let new_bits = if load_init {
                        old_bits | byte_mask
                    } else {
                        old_bits & !byte_mask
                    };
                    self.set_gpr_bits(rt, new_bits);
                }
            }
            Instruction::Sb { base, .. }
            | Instruction::Sh { base, .. }
            | Instruction::Sw { base, .. }
            | Instruction::Sd { base, .. }
            | Instruction::Swl { base, .. }
            | Instruction::Swr { base, .. }
            | Instruction::Sdl { base, .. }
            | Instruction::Sdr { base, .. }
            | Instruction::Swc1 { base, .. }
            | Instruction::Sdc1 { base, .. } => {
                if !self.gpr_init(base) {
                    return Err("store base register uninitialized");
                }
            }
            Instruction::Sc { rt, base, .. } | Instruction::Scd { rt, base, .. } => {
                if !self.gpr_init(base) {
                    return Err("sc/scd base register uninitialized");
                }
                self.set_gpr(rt, true);
            }
            Instruction::Lwc1 { ft, base, .. } => {
                if !self.gpr_init(base) {
                    return Err("fpu load base register uninitialized");
                }
                let fr = (ctx_before.cop0_status & COP0_STATUS_FR) != 0;
                self.set_fgr_word(ft, fr, load_init);
            }
            Instruction::Ldc1 { ft, base, .. } => {
                if !self.gpr_init(base) {
                    return Err("fpu load base register uninitialized");
                }
                let fr = (ctx_before.cop0_status & COP0_STATUS_FR) != 0;
                self.set_fgr_double(ft, fr, load_init);
            }
            Instruction::Mfc1 { rt, fs } => {
                let fr = (ctx_before.cop0_status & COP0_STATUS_FR) != 0;
                self.set_gpr(rt, self.fgr_word_init(fs, fr));
            }
            Instruction::Dmfc1 { rt, fs } => {
                let fr = (ctx_before.cop0_status & COP0_STATUS_FR) != 0;
                self.set_gpr(rt, self.fgr_double_init(fs, fr));
            }
            Instruction::Mtc1 { rt, fs } => {
                let fr = (ctx_before.cop0_status & COP0_STATUS_FR) != 0;
                self.set_fgr_word(fs, fr, self.gpr_init(rt));
            }
            Instruction::Dmtc1 { rt, fs } => {
                let fr = (ctx_before.cop0_status & COP0_STATUS_FR) != 0;
                self.set_fgr_double(fs, fr, self.gpr_init(rt));
            }
            Instruction::Cfc1 { rt, fs } => match fs {
                0 => self.set_gpr(rt, true),
                31 => self.set_gpr(rt, self.fcsr_flags_init && self.fp_cond),
                _ => return Err("unsupported cfc1 register"),
            },
            Instruction::Ctc1 { rt, fs } => {
                if !self.gpr_init(rt) {
                    return Err("ctc1 source register uninitialized");
                }
                if fs == 31 {
                    self.fcsr_flags_init = true;
                    self.fp_cond = true;
                }
            }
            Instruction::AddS { fd, fs, ft }
            | Instruction::SubS { fd, fs, ft }
            | Instruction::MulS { fd, fs, ft }
            | Instruction::DivS { fd, fs, ft } => {
                let ok = self.fgr_fs_word_init(fs, fr) && self.fgr_ft_word_init(ft);
                if !ok {
                    self.fcsr_flags_init = false;
                }
                self.set_fgr_fd_word(fd, ok);
            }
            Instruction::AbsS { fd, fs }
            | Instruction::NegS { fd, fs }
            | Instruction::SqrtS { fd, fs }
            | Instruction::CvtSW { fd, fs }
            | Instruction::CvtWS { fd, fs }
            | Instruction::TruncWS { fd, fs }
            | Instruction::RoundWS { fd, fs }
            | Instruction::CeilWS { fd, fs }
            | Instruction::FloorWS { fd, fs } => {
                let ok = self.fgr_fs_word_init(fs, fr);
                if !ok {
                    self.fcsr_flags_init = false;
                }
                self.set_fgr_fd_word(fd, ok);
            }
            Instruction::MovS { fd, fs } | Instruction::MovD { fd, fs } => {
                // Hardware `MOV.S` and `MOV.D` copy the full 64-bit physical FGR
                // from `even_under_fr0(fs)` into physical `fd` (`semantic/mod.rs:3840`).
                let src = Self::fgr_double_slot(fs, fr);
                self.fgr[fd as usize] = self.fgr[src];
            }
            Instruction::AddD { fd, fs, ft }
            | Instruction::SubD { fd, fs, ft }
            | Instruction::MulD { fd, fs, ft }
            | Instruction::DivD { fd, fs, ft } => {
                let ok = self.fgr_fs_double_init(fs, fr) && self.fgr_ft_double_init(ft);
                if !ok {
                    self.fcsr_flags_init = false;
                }
                self.set_fgr_fd_double(fd, ok);
            }
            Instruction::AbsD { fd, fs }
            | Instruction::NegD { fd, fs }
            | Instruction::SqrtD { fd, fs }
            | Instruction::CvtDL { fd, fs }
            | Instruction::CvtLD { fd, fs }
            | Instruction::TruncLD { fd, fs }
            | Instruction::RoundLD { fd, fs }
            | Instruction::CeilLD { fd, fs }
            | Instruction::FloorLD { fd, fs } => {
                let ok = self.fgr_fs_double_init(fs, fr);
                if !ok {
                    self.fcsr_flags_init = false;
                }
                self.set_fgr_fd_double(fd, ok);
            }
            Instruction::CvtDW { fd, fs }
            | Instruction::CvtDS { fd, fs }
            | Instruction::CvtLS { fd, fs }
            | Instruction::TruncLS { fd, fs }
            | Instruction::RoundLS { fd, fs }
            | Instruction::CeilLS { fd, fs }
            | Instruction::FloorLS { fd, fs } => {
                let ok = self.fgr_fs_word_init(fs, fr);
                if !ok {
                    self.fcsr_flags_init = false;
                }
                self.set_fgr_fd_double(fd, ok);
            }
            Instruction::CvtSD { fd, fs }
            | Instruction::CvtSL { fd, fs }
            | Instruction::CvtWD { fd, fs }
            | Instruction::TruncWD { fd, fs }
            | Instruction::RoundWD { fd, fs }
            | Instruction::CeilWD { fd, fs }
            | Instruction::FloorWD { fd, fs } => {
                let ok = self.fgr_fs_double_init(fs, fr);
                if !ok {
                    self.fcsr_flags_init = false;
                }
                self.set_fgr_fd_word(fd, ok);
            }
            Instruction::CEqS { fs, ft }
            | Instruction::CLtS { fs, ft }
            | Instruction::CLeS { fs, ft }
            | Instruction::CCondS { fs, ft, .. } => {
                let ok = self.fgr_fs_word_init(fs, fr) && self.fgr_ft_word_init(ft);
                self.fp_cond = ok;
                if !ok {
                    self.fcsr_flags_init = false;
                }
            }
            Instruction::CEqD { fs, ft }
            | Instruction::CLtD { fs, ft }
            | Instruction::CLeD { fs, ft }
            | Instruction::CCondD { fs, ft, .. } => {
                let ok = self.fgr_fs_double_init(fs, fr) && self.fgr_ft_double_init(ft);
                self.fp_cond = ok;
                if !ok {
                    self.fcsr_flags_init = false;
                }
            }
            Instruction::Beq { rs, rt, .. }
            | Instruction::Bne { rs, rt, .. }
            | Instruction::Beql { rs, rt, .. }
            | Instruction::Bnel { rs, rt, .. } => {
                if rs != rt && (!self.gpr_init(rs) || !self.gpr_init(rt)) {
                    return Err("branch condition register uninitialized");
                }
            }
            Instruction::Blez { rs, .. }
            | Instruction::Bgtz { rs, .. }
            | Instruction::Bltz { rs, .. }
            | Instruction::Bgez { rs, .. }
            | Instruction::Blezl { rs, .. }
            | Instruction::Bgtzl { rs, .. }
            | Instruction::Bltzl { rs, .. }
            | Instruction::Bgezl { rs, .. } => {
                if !self.gpr_init(rs) {
                    return Err("branch condition register uninitialized");
                }
            }
            Instruction::Bltzal { rs, .. }
            | Instruction::Bgezal { rs, .. }
            | Instruction::Bltzall { rs, .. }
            | Instruction::Bgezall { rs, .. } => {
                if !self.gpr_init(rs) {
                    return Err("branch-and-link condition register uninitialized");
                }
                self.set_gpr(31, true);
            }
            Instruction::Bc1t { .. }
            | Instruction::Bc1f { .. }
            | Instruction::Bc1tl { .. }
            | Instruction::Bc1fl { .. } => {
                if !self.fp_cond {
                    return Err("fpu branch condition uninitialized");
                }
            }
            Instruction::J { .. } => {}
            Instruction::Jal { .. } => self.set_gpr(31, true),
            Instruction::Jr { rs } => {
                if !self.gpr_init(rs) {
                    return Err("jr target register uninitialized");
                }
            }
            Instruction::Jalr { rd, rs } => {
                if !self.gpr_init(rs) {
                    return Err("jalr target register uninitialized");
                }
                self.set_gpr(rd, true);
            }
            Instruction::Mfc0 { rt, cop0d } | Instruction::Dmfc0 { rt, cop0d } => {
                // Track exact COP0 TLB register initializedness and COP0 write-latch
                // reads (regs 7, 21..=25, 31 per `cop0.rs:111`). Count (9) and
                // Random (1) are timing/nondeterministic; other cold-reset
                // COP0 registers are deterministic.
                match cop0d {
                    0 => self.set_gpr(rt, self.cop0_index_init),
                    1 | 9 => self.set_gpr(rt, false),
                    2 => self.set_gpr(rt, self.cop0_entry_lo0_init),
                    3 => self.set_gpr(rt, self.cop0_entry_lo1_init),
                    5 => self.set_gpr(rt, self.cop0_page_mask_init),
                    7 | 21..=25 | 31 => self.set_gpr(rt, self.cop0_write_latch_init),
                    10 => {
                        if self.cop0_entry_hi_init {
                            self.set_gpr(rt, true);
                        } else {
                            self.set_gpr(rt, false);
                            if rt != 0 {
                                self.entry_hi_saved_mask |= 1u32 << rt;
                            }
                        }
                    }
                    12 => self.set_gpr(rt, self.cop0_status_init),
                    _ => self.set_gpr(rt, true),
                }
            }
            Instruction::Mtc0 { rt, cop0d } | Instruction::Dmtc0 { rt, cop0d } => {
                let src_init = self.gpr_init(rt);
                if cop0d == 10 {
                    if src_init {
                        self.cop0_entry_hi_init = true;
                        self.cop0_write_latch_init = true;
                    } else if (self.entry_hi_saved_mask & (1u32 << rt)) != 0 {
                        // Restoring the saved cold-reset EntryHi after `tlbwi`
                        // keeps `cop0_entry_hi_init = false` AND taints the COP0
                        // write-latch so latch-backed reads (regs 7, 21..=25, 31)
                        // cannot launder the uninitialized EntryHi value.
                        self.cop0_entry_hi_init = false;
                        self.cop0_write_latch_init = false;
                    } else {
                        return Err("mtc0 EntryHi source register uninitialized");
                    }
                } else {
                    if !src_init {
                        return Err("mtc0 source register uninitialized");
                    }
                    self.cop0_write_latch_init = true;
                    match cop0d {
                        0 => self.cop0_index_init = true,
                        2 => self.cop0_entry_lo0_init = true,
                        3 => self.cop0_entry_lo1_init = true,
                        5 => self.cop0_page_mask_init = true,
                        12 => self.cop0_status_init = true,
                        _ => {}
                    }
                }
            }
            Instruction::Cache { base, .. } => {
                if !self.gpr_init(base) {
                    return Err("cache base register uninitialized");
                }
            }
            Instruction::Tlbwi => {
                let invalid_entry = self.cop0_entry_lo0_init
                    && self.cop0_entry_lo1_init
                    && (ctx_before.cop0_entry_lo0 & TLB_ENTRY_LO_VALID) == 0
                    && (ctx_before.cop0_entry_lo1 & TLB_ENTRY_LO_VALID) == 0;
                if !(self.cop0_index_init
                    && self.cop0_entry_lo0_init
                    && self.cop0_entry_lo1_init
                    && (self.cop0_page_mask_init || invalid_entry)
                    && self.cop0_entry_hi_init)
                {
                    return Err("tlbwi with uninitialized CP0 TLB register");
                }
                if ctx_before.cop0_index >= 32 {
                    return Err("tlbwi Index out of bounds");
                }
                if self.cop0_page_mask_init {
                    let pm = ctx_before.cop0_page_mask;
                    if (pm & !TLB_PAGE_MASK_BITS) != 0 || !SUPPORTED_PAGE_MASKS.contains(&pm) {
                        return Err("tlbwi unsupported PageMask");
                    }
                }
                let idx = ctx_before.cop0_index as usize;
                self.tlb_slot_written[idx] = true;
                self.tlb_slot_page_mask_init[idx] = self.cop0_page_mask_init;
            }
            Instruction::Tlbwr => {
                return Err("tlbwr uses nondeterministic Random index");
            }
            Instruction::Tlbr => {
                if !self.cop0_index_init || ctx_before.cop0_index >= 32 {
                    return Err("tlbr with uninitialized or out-of-bounds Index");
                }
                let idx = ctx_before.cop0_index as usize;
                let written = self.tlb_slot_written[idx];
                self.cop0_page_mask_init = written && self.tlb_slot_page_mask_init[idx];
                self.cop0_entry_hi_init = written;
                self.cop0_entry_lo0_init = written;
                self.cop0_entry_lo1_init = written;
            }
            Instruction::Tlbp => {
                if !self.cop0_entry_hi_init
                    || !self
                        .tlb_slot_written
                        .iter()
                        .zip(self.tlb_slot_page_mask_init)
                        .all(|(&w, pm)| w && pm)
                {
                    return Err("tlbp with uninitialized EntryHi or incomplete TLB");
                }
                self.cop0_index_init = true;
            }
            _ => return Err("unmodeled instruction for boot stage-2 taint proof"),
        }
        Ok(())
    }
}

/// Evaluate whether a branch-likely instruction actually took its branch (and
/// therefore executed its delay slot) directly from the pre-step CPU state.
/// Returns `None` for non-branch-likely instructions (whose delay slots always
/// execute). Using the exact condition avoids confusing a taken `b*l +1`
/// (which lands at `pc + 8` after executing its delay slot) with a not-taken
/// branch-likely that nullified its delay slot.
fn branch_likely_taken(insn: Instruction, ctx_before: &RecompContext) -> Option<bool> {
    match insn {
        Instruction::Beql { rs, rt, .. } => Some(ctx_before.r(rs) == ctx_before.r(rt)),
        Instruction::Bnel { rs, rt, .. } => Some(ctx_before.r(rs) != ctx_before.r(rt)),
        Instruction::Blezl { rs, .. } => Some((ctx_before.r(rs) as i64) <= 0),
        Instruction::Bgtzl { rs, .. } => Some((ctx_before.r(rs) as i64) > 0),
        Instruction::Bltzl { rs, .. } | Instruction::Bltzall { rs, .. } => {
            Some((ctx_before.r(rs) as i64) < 0)
        }
        Instruction::Bgezl { rs, .. } | Instruction::Bgezall { rs, .. } => {
            Some((ctx_before.r(rs) as i64) >= 0)
        }
        Instruction::Bc1tl { .. } => Some(ctx_before.fpu_cond),
        Instruction::Bc1fl { .. } => Some(!ctx_before.fpu_cond),
        _ => None,
    }
}

fn resolve_rom_tv_type(rom_bytes: &[u8]) -> TvType {
    rom_bytes
        .get(0x3e)
        .copied()
        .and_then(|code| TvType::from_destination_code(code).ok().flatten())
        .unwrap_or(TvType::Ntsc)
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let chunk = bytes.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
}

fn is_tlb_mapped_code_va(va: u32) -> bool {
    (MIN_KUSEG_VA..RDRAM_KSEG0_START).contains(&va) || va >= KSEG2_START
}

fn same_tlb_segment(a: u32, b: u32) -> bool {
    ((MIN_KUSEG_VA..RDRAM_KSEG0_START).contains(&a)
        && (MIN_KUSEG_VA..RDRAM_KSEG0_START).contains(&b))
        || (a >= KSEG2_START && b >= KSEG2_START)
}

fn tlb_entry_is_parked_invalid(entry: TlbEntryRaw) -> bool {
    let hi_low = entry.entry_hi as u32;
    let is_kseg0_or_kseg1 = (RDRAM_KSEG0_START..KSEG2_START).contains(&hi_low);
    let both_invalid = (entry.entry_lo0 & TLB_ENTRY_LO_VALID == 0)
        && (entry.entry_lo1 & TLB_ENTRY_LO_VALID == 0);
    is_kseg0_or_kseg1 && both_invalid
}

/// CP0 Status bits that change VR4300 virtual-address routing away from
/// 32-bit Kernel TLB translation: `ERL` (bit 2, bypasses TLB for KUSEG),
/// `KSU` (bits 4:3, User/Supervisor mode), and `UX`/`SX`/`KX` (bits 7:5, 64-bit modes).
const COP0_STATUS_TLB_UNSUPPORTED_MODE_MASK: u32 =
    (1 << 2) | (0b11 << 3) | (1 << 5) | (1 << 6) | (1 << 7);

fn validate_complete_boot_tlb(
    tlb_entries: &[TlbEntryRaw; 32],
    tlb_slot_written: &[bool; 32],
    entry_hi_init: bool,
    status_at_transfer: u32,
) -> Result<(), String> {
    if (status_at_transfer & COP0_STATUS_TLB_UNSUPPORTED_MODE_MASK) != 0 {
        return Err(format!(
            "unsupported transfer-time CP0 Status address mode 0x{status_at_transfer:08x} for TLB-mapped stage-2"
        ));
    }
    if !tlb_slot_written.iter().all(|&w| w) {
        let count = tlb_slot_written.iter().filter(|&&w| w).count();
        return Err(format!(
            "boot TLB state incomplete ({count}/32 slots written via tlbwi)"
        ));
    }
    for (idx, &entry) in tlb_entries.iter().enumerate() {
        if (entry.page_mask & !TLB_PAGE_MASK_BITS) != 0
            || !SUPPORTED_PAGE_MASKS.contains(&entry.page_mask)
        {
            return Err(format!(
                "TLB slot {idx} has unsupported PageMask 0x{:08x}",
                entry.page_mask
            ));
        }
        if !entry_hi_init && !tlb_entry_is_parked_invalid(entry) {
            let global = (entry.entry_lo0 & TLB_ENTRY_LO_GLOBAL != 0)
                && (entry.entry_lo1 & TLB_ENTRY_LO_GLOBAL != 0);
            if !global {
                return Err(format!(
                    "TLB slot {idx} is non-Global with uninitialized transfer-time EntryHi"
                ));
            }
        }
    }
    Ok(())
}

fn build_tlb_check_ctx(
    tlb_entries: &[TlbEntryRaw; 32],
    status: u32,
    entry_hi: u64,
) -> RecompContext {
    let mut check = RecompContext::new();
    check.tlb_entries.replace(*tlb_entries);
    check.cop0_status = status;
    check.cop0_entry_hi = entry_hi;
    check
}

/// Translate `va` through a validated complete 32-entry TLB under the actual
/// transfer-time `CP0 Status`, refusing any fault, unsupported address mode
/// (`ERL=1`, non-Kernel, 64-bit), invalid `PageMask`, competing duplicate match,
/// ASID dependence when `entry_hi` is unknown, or non-RDRAM physical address.
fn translate_boot_tlb_va(
    tlb_entries: &[TlbEntryRaw; 32],
    status_at_transfer: u32,
    entry_hi: Option<u64>,
    va: u32,
) -> Option<u32> {
    if (status_at_transfer & COP0_STATUS_TLB_UNSUPPORTED_MODE_MASK) != 0
        || !is_tlb_mapped_code_va(va)
        || !va.is_multiple_of(4)
    {
        return None;
    }
    match entry_hi {
        Some(eh) => {
            let check = build_tlb_check_ctx(tlb_entries, status_at_transfer, eh);
            let pa = check
                .translate_instruction_address_diagnostic_v1(va)
                .ok()?
                .get();
            (pa < RDRAM_LEN as u32).then_some(pa)
        }
        None => {
            let mut check = build_tlb_check_ctx(tlb_entries, status_at_transfer, 0);
            let first = check
                .translate_instruction_address_diagnostic_v1(va)
                .ok()?
                .get();
            if first >= RDRAM_LEN as u32 {
                return None;
            }
            for asid in 1u64..=255 {
                check.write_cop0_64(10, asid);
                let next = check
                    .translate_instruction_address_diagnostic_v1(va)
                    .ok()?
                    .get();
                if next != first {
                    return None;
                }
            }
            Some(first)
        }
    }
}

/// Intersect a contiguous written physical RDRAM span `[phys_lo, phys_hi)` with
/// the maximal contiguous constant-delta VA-to-PA TLB-translated span around
/// `(target_va, target_pa)` inside the same TLB segment.
fn derive_tlb_contiguous_span(
    tlb_entries: &[TlbEntryRaw; 32],
    status_at_transfer: u32,
    entry_hi: Option<u64>,
    target_va: u32,
    target_pa: u32,
    phys_lo: u32,
    phys_hi: u32,
) -> Option<(u32, u32, u32, u32)> {
    let matches_word = |va: u32, expected_pa: u32| -> bool {
        same_tlb_segment(va, target_va)
            && translate_boot_tlb_va(tlb_entries, status_at_transfer, entry_hi, va)
                == Some(expected_pa)
    };
    if !(phys_lo <= target_pa && target_pa + 4 <= phys_hi) || !matches_word(target_va, target_pa) {
        return None;
    }

    let max_back = target_pa - phys_lo;
    let max_fwd = phys_hi - target_pa;

    // Expand backward page-by-page (minimum VR4300 TLB page is 4 KiB).
    let mut va_start = target_va;
    let mut pa_start = target_pa;
    let page_off = target_va & (TLB_PAGE_BYTES - 1);
    let first_back = max_back.min(page_off);
    if first_back > 0 {
        let cand_va = target_va.checked_sub(first_back)?;
        let cand_pa = target_pa - first_back;
        if matches_word(cand_va, cand_pa) {
            va_start = cand_va;
            pa_start = cand_pa;
        }
    }
    if (va_start & (TLB_PAGE_BYTES - 1)) == 0 {
        while pa_start > phys_lo {
            let step = (pa_start - phys_lo).min(TLB_PAGE_BYTES);
            let Some(cand_va) = va_start.checked_sub(step) else {
                break;
            };
            let cand_pa = pa_start - step;
            if matches_word(cand_va, cand_pa) && matches_word(va_start - 4, pa_start - 4) {
                va_start = cand_va;
                pa_start = cand_pa;
            } else {
                break;
            }
        }
    }

    // Expand forward page-by-page.
    let mut va_end = target_va.checked_add(4)?;
    let mut pa_end = target_pa.checked_add(4)?;
    let page_rem = TLB_PAGE_BYTES - (va_end & (TLB_PAGE_BYTES - 1));
    let rem_to_page_end = if page_rem == TLB_PAGE_BYTES {
        0
    } else {
        page_rem
    };
    let first_fwd = (max_fwd - 4).min(rem_to_page_end);
    if first_fwd > 0 {
        let cand_va_end = va_end.checked_add(first_fwd)?;
        let cand_pa_end = pa_end + first_fwd;
        if matches_word(cand_va_end - 4, cand_pa_end - 4) {
            va_end = cand_va_end;
            pa_end = cand_pa_end;
        }
    }
    if (va_end & (TLB_PAGE_BYTES - 1)) == 0 {
        while pa_end < phys_hi {
            let step = (phys_hi - pa_end).min(TLB_PAGE_BYTES);
            let Some(cand_va_end) = va_end.checked_add(step) else {
                break;
            };
            let cand_pa_end = pa_end + step;
            if matches_word(va_end, pa_end) && matches_word(cand_va_end - 4, cand_pa_end - 4) {
                va_end = cand_va_end;
                pa_end = cand_pa_end;
            } else {
                break;
            }
        }
    }

    if va_start >= va_end
        || (va_end - va_start) != (pa_end - pa_start)
        || !matches_word(va_start, pa_start)
        || !matches_word(va_end - 4, pa_end - 4)
    {
        return None;
    }
    Some((va_start, va_end, pa_start, pa_end))
}

fn verify_tlb_span_exact(
    tlb_entries: &[TlbEntryRaw; 32],
    status_at_transfer: u32,
    entry_hi: Option<u64>,
    va_start: u32,
    va_end: u32,
    phys_start: u32,
) -> bool {
    let Some(len) = va_end.checked_sub(va_start) else {
        return false;
    };
    if len == 0 || !va_start.is_multiple_of(4) || !va_end.is_multiple_of(4) || !phys_start.is_multiple_of(4) {
        return false;
    }
    let Some(phys_end) = phys_start.checked_add(len) else {
        return false;
    };
    if phys_end as usize > RDRAM_LEN {
        return false;
    }
    let mut cursor = va_start;
    while cursor < va_end {
        let page_next = (cursor & !(TLB_PAGE_BYTES - 1))
            .checked_add(TLB_PAGE_BYTES)
            .unwrap_or(u32::MAX);
        let chunk_end = va_end.min(page_next);
        let expected_start = phys_start + (cursor - va_start);
        if !same_tlb_segment(cursor, va_start)
            || translate_boot_tlb_va(tlb_entries, status_at_transfer, entry_hi, cursor)
                != Some(expected_start)
        {
            return false;
        }
        let last_word = chunk_end - 4;
        if last_word != cursor {
            let expected_end = phys_start + (last_word - va_start);
            if !same_tlb_segment(last_word, va_start)
                || translate_boot_tlb_va(tlb_entries, status_at_transfer, entry_hi, last_word)
                    != Some(expected_end)
            {
                return false;
            }
        }
        if chunk_end == va_end {
            break;
        }
        cursor = chunk_end;
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SingleStage2Run {
    transfer_pc: u32,
    target_va: u32,
    output_va_start: u32,
    output_va_end: u32,
    /// `Some(phys_start)` when `output_va_start` is TLB-mapped (`KUSEG`/`KSEG2`);
    /// `None` when direct-mapped KSEG0 (`output_va_start - 0x8000_0000`).
    output_phys_start: Option<u32>,
    output_bytes: Vec<u8>,
    /// True iff all 32 TLB slots were cleanly written and validated at transfer time.
    boot_tlb_complete: bool,
    tlb_entries: [TlbEntryRaw; 32],
    /// Actual `CP0 Status` at transfer time (determines ERL/KSU/UX/SX/KX routing).
    status_at_transfer: u32,
    /// Concrete `EntryHi` at transfer time if initialized, or `None` when
    /// transfer-time `EntryHi` is unknown (requiring `G=1` + 256-ASID invariance).
    entry_hi_at_transfer: Option<u64>,
}

impl SingleStage2Run {
    fn phys_start(&self) -> u32 {
        self.output_phys_start
            .unwrap_or_else(|| self.output_va_start - RDRAM_KSEG0_START)
    }

    fn phys_end(&self) -> u32 {
        self.phys_start() + (self.output_va_end - self.output_va_start)
    }
}

fn run_single_boot_stage2(
    rom: &NormalizedRom,
    boot_va_start: u32,
    boot_va_end: u32,
    entry_pc: u32,
    expected_transfer: Option<(u32, u32)>,
    fill_byte: u8,
) -> Result<SingleStage2Run, String> {
    let boot_phys = direct_mapped_physical_span(boot_va_start, boot_va_end)
        .ok_or_else(|| "boot VA span is not direct-mapped".to_owned())?;
    if boot_phys.end as usize > RDRAM_LEN {
        return Err("boot physical span exceeds 8 MiB RDRAM".to_owned());
    }
    let boot_len = (boot_va_end - boot_va_start) as usize;
    let boot_rom_start = BOOT_COPY_ROM_START as usize;
    let boot_rom_end = boot_rom_start
        .checked_add(boot_len)
        .ok_or_else(|| "boot ROM span overflow".to_owned())?;
    let boot_bytes = rom
        .bytes
        .get(boot_rom_start..boot_rom_end)
        .ok_or_else(|| "boot ROM bytes out of range".to_owned())?;

    let fill_word = u32::from_be_bytes([fill_byte; 4]);
    let mut rdram_backing = vec![fill_byte; RDRAM_LEN];

    let mut state = Stage2ThreadState {
        written_mask: vec![0u8; RDRAM_LEN.div_ceil(8)],
        init_mask: vec![0u8; RDRAM_LEN.div_ceil(8)],
        pif_ram: [0u32; 16],
        pi_dram_addr: 0,
        pi_cart_addr: 0,
        pending_pi_dma: None,
        step_store_value_init: true,
        step_read_uninit: false,
        active: false,
        violation: false,
    };

    let ipl3 = Ipl3Build::identify(&rom.bytes);
    let tv_type = resolve_rom_tv_type(&rom.bytes);
    {
        let mut setup_mem = Rdram::new(&mut rdram_backing);
        for (address, value) in IplBootGlobals::cold(tv_type, ipl3).words() {
            let off = address.offset();
            setup_mem.store_w(0xffff_ffff_8000_0000 | u64::from(off), value);
            state.mark_init_range(off, 4, true);
        }
        for (offset, &byte) in boot_bytes.iter().enumerate() {
            setup_mem.store_b(
                0xffff_ffff_8000_0000 | u64::from(boot_phys.start + offset as u32),
                u32::from(byte),
            );
        }
        state.mark_init_range(boot_phys.start, boot_len as u32, true);
    }
    if let Some(writeback) = fn64_abi::Ipl3RspWriteback::from_rom(&rom.bytes) {
        if writeback
            .overlapping_row(boot_phys.start..boot_phys.end)
            .is_none()
        {
            writeback.install(&mut rdram_backing);
            let mut probe0 = vec![0x00u8; RDRAM_LEN];
            let mut probe1 = vec![0xffu8; RDRAM_LEN];
            writeback.install(&mut probe0);
            writeback.install(&mut probe1);
            for (raw_idx, (&b0, &b1)) in probe0.iter().zip(probe1.iter()).enumerate() {
                if b0 == b1 {
                    let phys = (raw_idx ^ 3) as u32;
                    state.mark_init_range(phys, 1, true);
                }
            }
        }
    }

    let guard = Stage2StateGuard::install(state)
        .ok_or_else(|| "boot stage-2 observer already active".to_owned())?;

    let mut ctx = RecompContext::new();
    ctx.initialize_invalid_tlb_entries();
    ctx.cop0_status = BOOT_INITIAL_COP0_STATUS;
    ctx.cop0_index = fill_word;
    ctx.cop0_entry_lo0 = fill_word;
    ctx.cop0_entry_lo1 = fill_word;
    ctx.cop0_page_mask = 0;
    ctx.cop0_entry_hi = u64::from(fill_byte);
    for reg in 1u8..=30 {
        ctx.set_r32(reg, fill_word as i32);
    }
    ctx.set_r32(31, SENTINEL_RETURN_PC as i32);
    ctx.set_thread_return_pc(Some(SENTINEL_RETURN_PC));

    let mut taint = Stage2RegTaint::new();
    let mut catalog = DynamicMappedUnitCatalogV1::new_linked();
    let mut mmio_port = Stage2MmioPort;
    let mut cartridge_port = Stage2CartridgePort {
        rom_bytes: &rom.bytes,
    };

    guard.set_active(true);
    let exec_result: Result<(u32, u32), String> = {
        let mut mem = Rdram::new(&mut rdram_backing);
        let mut pc = entry_pc;
        let mut total_insns = 0u64;
        let mut dma_transfers = 0u32;
        let mut dma_bytes = 0u64;

        loop {
            if guard.had_violation() {
                break Err(format!("boot stage-2 violation before 0x{pc:08x}"));
            }
            if !pc.is_multiple_of(4) || pc < boot_va_start || pc >= boot_va_end {
                break Err(format!("pc 0x{pc:08x} outside boot before transfer"));
            }
            let pc_pa = boot_phys.start + (pc - boot_va_start);
            if guard.word_was_written(pc_pa) {
                break Err(format!("self-modifying boot fetch at 0x{pc:08x}"));
            }
            let rel = (pc - boot_va_start) as usize;
            let Some(word) = read_u32_be(boot_bytes, rel) else {
                break Err(format!("pc 0x{pc:08x} unreadable"));
            };
            let insn = decode(word);
            let delay_insn = if insn.has_delay_slot() {
                if pc.checked_add(4).is_none_or(|delay| delay >= boot_va_end) {
                    break Err(format!("delay slot at 0x{pc:08x} outside boot"));
                }
                if guard.word_was_written(pc_pa + 4) {
                    break Err(format!(
                        "self-modifying boot delay-slot fetch at 0x{:08x}",
                        pc + 4
                    ));
                }
                let Some(delay_word) = read_u32_be(boot_bytes, rel + 4) else {
                    break Err(format!("delay slot at 0x{:08x} unreadable", pc + 4));
                };
                Some(decode(delay_word))
            } else {
                None
            };

            // Determine whether the memory store (if any) in this 1-2 insn unit
            // carries an initialized value. If the delay slot is a store after
            // a link instruction (`jal`/`jalr`/`*al`), `$ra`/`rd` is already
            // initialized before the delay slot runs.
            let mut preview_taint = taint;
            let fr_before = (ctx.cop0_status & COP0_STATUS_FR) != 0;
            if let Some(d_insn) = delay_insn {
                match insn {
                    Instruction::Jal { .. }
                    | Instruction::Bltzal { .. }
                    | Instruction::Bgezal { .. }
                    | Instruction::Bltzall { .. }
                    | Instruction::Bgezall { .. } => preview_taint.set_gpr(31, true),
                    Instruction::Jalr { rd, .. } => preview_taint.set_gpr(rd, true),
                    _ => {}
                }
                guard.prepare_step(preview_taint.store_value_init(d_insn, fr_before));
            } else {
                guard.prepare_step(taint.store_value_init(insn, fr_before));
            }

            let ctx_before = ctx.clone();
            let step_budget = InstructionBudget::new(2).expect("nonzero budget");
            let mut port = MemoryPort::new(&mut mmio_port, &mut cartridge_port);
            let fast_run = match catalog.activate_and_run_fast_with_memory_port(
                ExecutionKey::new(BankId::new(0), GuestPc::new(pc)),
                step_budget,
                &mut ctx,
                &mut mem,
                &mut port,
                |_| false,
            ) {
                Ok(run) => run,
                Err(error) => break Err(format!("guest fault at 0x{pc:08x}: {error:?}")),
            };
            drop(port);

            let read_uninit = guard.step_read_uninit();
            let next_pc = match fast_run.run.exit {
                BlockExit::Transfer(next)
                | BlockExit::Checkpoint(next)
                | BlockExit::Yield(next) => {
                    if fast_run.run.instructions == 0 {
                        break Err(format!("zero progress at 0x{pc:08x}"));
                    }
                    next.pc.get()
                }
                BlockExit::ResolveTransfer { target_pc, .. }
                | BlockExit::ResolveCall { target_pc, .. } => {
                    if fast_run.run.instructions == 0 {
                        break Err(format!("zero progress at 0x{pc:08x}"));
                    }
                    target_pc.get()
                }
                other => break Err(format!("unexpected exit at 0x{pc:08x}: {other:?}")),
            };

            if let Some(d_insn) = delay_insn {
                if let Err(reason) = taint.step_insn(insn, &ctx_before, false) {
                    break Err(format!("taint violation at 0x{pc:08x}: {reason}"));
                }
                let delay_executed = branch_likely_taken(insn, &ctx_before).unwrap_or(true);
                if delay_executed {
                    // Link instructions write `$ra` / `rd = sign_ext(pc + 8)`
                    // architecturally BEFORE the delay slot runs (`semantic/mod.rs:1823`).
                    let mut delay_ctx = ctx_before.clone();
                    let link_val = pc.wrapping_add(8) as i32;
                    match insn {
                        Instruction::Jal { .. }
                        | Instruction::Bltzal { .. }
                        | Instruction::Bgezal { .. }
                        | Instruction::Bltzall { .. }
                        | Instruction::Bgezall { .. } => delay_ctx.set_r32(31, link_val),
                        Instruction::Jalr { rd, .. } => delay_ctx.set_r32(rd, link_val),
                        _ => {}
                    }
                    if let Err(reason) = taint.step_insn(d_insn, &delay_ctx, read_uninit) {
                        break Err(format!(
                            "delay-slot taint violation at 0x{:08x}: {reason}",
                            pc + 4
                        ));
                    }
                }
            } else if let Err(reason) = taint.step_insn(insn, &ctx_before, read_uninit) {
                break Err(format!("taint violation at 0x{pc:08x}: {reason}"));
            }

            if let Some((dram_phys, cart_addr, len)) = guard.take_pending_dma() {
                let blocks = PiBlocks::new(dram_phys, len);
                let dram_end = blocks.written_end().unwrap_or(dram_phys);
                if dram_end as usize > RDRAM_LEN {
                    break Err(format!(
                        "PI DMA destination end 0x{dram_end:08x} exceeds 8 MiB RDRAM"
                    ));
                }
                let fetched_len = blocks.fetched();
                dma_transfers = dma_transfers.saturating_add(1);
                dma_bytes = dma_bytes.saturating_add(u64::from(fetched_len));
                if dma_transfers > MAX_STAGE2_DMA_TRANSFERS {
                    break Err(format!(
                        "exceeded {MAX_STAGE2_DMA_TRANSFERS}-transfer boot stage-2 PI DMA limit"
                    ));
                }
                if dma_bytes > MAX_STAGE2_DMA_BYTES {
                    break Err(format!(
                        "exceeded {MAX_STAGE2_DMA_BYTES}-byte cumulative boot stage-2 PI DMA limit"
                    ));
                }
                let Some(rom_start) = decode_cart_rom_transfer(cart_addr, fetched_len) else {
                    break Err(format!(
                        "unsupported PI DMA source cart=0x{cart_addr:08x} fetched=0x{fetched_len:x}"
                    ));
                };
                let Some(rom_end) = (rom_start as usize).checked_add(fetched_len as usize) else {
                    break Err("PI DMA ROM end overflow".to_owned());
                };
                let Some(fetched) = rom.bytes.get(rom_start as usize..rom_end) else {
                    break Err(format!(
                        "PI DMA ROM range [0x{rom_start:x},0x{rom_end:x}) out of bounds"
                    ));
                };
                total_insns =
                    total_insns.saturating_add(u64::from(fetched_len).div_ceil(4).max(1));
                if total_insns > MAX_STAGE2_BOOT_INSNS {
                    break Err(format!(
                        "exceeded {MAX_STAGE2_BOOT_INSNS}-instruction boot stage-2 limit during PI DMA"
                    ));
                }
                guard.set_active(false);
                for run in blocks.runs() {
                    let bytes = &fetched[run.fetched as usize..][..run.len as usize];
                    for (offset, &byte) in bytes.iter().enumerate() {
                        mem.store_b(
                            0xffff_ffff_8000_0000 | u64::from(run.dram + offset as u32),
                            u32::from(byte),
                        );
                    }
                    if !guard.record_dma_written(run.dram, run.len) {
                        guard.set_active(true);
                        break;
                    }
                }
                guard.set_active(true);
                let next = blocks.addresses(cart_addr);
                guard.update_pi_latches(next.dram, next.cart);
                if guard.had_violation() {
                    break Err(format!("PI DMA recording violation at 0x{pc:08x}"));
                }
            }

            total_insns = total_insns.saturating_add(u64::from(fast_run.run.instructions));
            if total_insns > MAX_STAGE2_BOOT_INSNS {
                break Err(format!(
                    "exceeded {MAX_STAGE2_BOOT_INSNS}-instruction boot stage-2 limit (last pc=0x{pc:08x})"
                ));
            }
            if guard.had_violation() {
                break Err(format!("boot stage-2 violation at 0x{pc:08x}"));
            }

            let leaves_boot = next_pc < boot_va_start || next_pc >= boot_va_end;
            if leaves_boot {
                if let Some((exp_pc, exp_tgt)) = expected_transfer {
                    if pc != exp_pc || next_pc != exp_tgt {
                        break Err(format!(
                            "transfer mismatch: got 0x{pc:08x} -> 0x{next_pc:08x}, expected 0x{exp_pc:08x} -> 0x{exp_tgt:08x}"
                        ));
                    }
                }
                break Ok((pc, next_pc));
            }
            pc = next_pc;
        }
    };

    let (violation, written_mask, init_mask) = guard.finish();
    let (transfer_pc, target_va) = exec_result?;
    if violation {
        return Err("boot stage-2 violation".to_owned());
    }
    if !target_va.is_multiple_of(4) {
        return Err(format!("boot stage-2 target 0x{target_va:08x} is unaligned"));
    }

    if !taint.cop0_status_init {
        return Err("boot stage-2 CP0 Status is uninitialized at transfer".to_owned());
    }
    let status_at_transfer = ctx.cop0_status;
    let tlb_entries = *ctx.tlb_entries;
    let boot_tlb_complete = validate_complete_boot_tlb(
        &tlb_entries,
        &taint.tlb_slot_written,
        taint.cop0_entry_hi_init,
        status_at_transfer,
    )
    .is_ok();
    let entry_hi_at_transfer = taint.cop0_entry_hi_init.then_some(ctx.cop0_entry_hi);

    let (target_pa, is_tlb_target) =
        if (RDRAM_KSEG0_START..RDRAM_KSEG0_END).contains(&target_va) {
            let in_kernel_mode = ((status_at_transfer >> 3) & 0b11) == 0
                || (status_at_transfer & ((1 << 1) | (1 << 2))) != 0;
            if !in_kernel_mode {
                return Err(format!(
                    "boot stage-2 KSEG0 target 0x{target_va:08x} with non-Kernel CP0 Status 0x{status_at_transfer:08x}"
                ));
            }
            ((target_va - RDRAM_KSEG0_START) as usize, false)
        } else if is_tlb_mapped_code_va(target_va) {
            validate_complete_boot_tlb(
                &tlb_entries,
                &taint.tlb_slot_written,
                taint.cop0_entry_hi_init,
                status_at_transfer,
            )?;
            let pa = translate_boot_tlb_va(
                &tlb_entries,
                status_at_transfer,
                entry_hi_at_transfer,
                target_va,
            )
            .ok_or_else(|| {
                format!(
                    "boot stage-2 TLB target 0x{target_va:08x} did not translate cleanly into 8 MiB RDRAM"
                )
            })?;
            (pa as usize, true)
        } else {
            return Err(format!(
                "boot stage-2 target 0x{target_va:08x} is neither KSEG0 RDRAM nor a TLB-mapped segment"
            ));
        };

    if !byte_bit(&written_mask, target_pa) || !byte_bit(&init_mask, target_pa) {
        return Err(format!(
            "boot stage-2 target 0x{target_va:08x} (phys 0x{target_pa:08x}) was not deterministically written during boot"
        ));
    }

    // Expand to the maximal contiguous written span containing `target_pa`,
    // clamped inward to 4-byte boundaries and disjoint from `boot` when
    // `target_pa` itself lies outside `boot`.
    let mut start_pa = target_pa;
    while start_pa > 0 && byte_bit(&written_mask, start_pa - 1) {
        start_pa -= 1;
    }
    let mut end_pa = target_pa;
    while end_pa < RDRAM_LEN && byte_bit(&written_mask, end_pa) {
        end_pa += 1;
    }
    if target_pa < boot_phys.start as usize && end_pa > boot_phys.start as usize {
        end_pa = boot_phys.start as usize;
    } else if target_pa >= boot_phys.end as usize && start_pa < boot_phys.end as usize {
        start_pa = boot_phys.end as usize;
    }
    // Round start up and end down to 4-byte alignment while keeping target_pa inside.
    let aligned_start_pa = (start_pa + 3) & !3;
    let aligned_end_pa = end_pa & !3;
    if aligned_start_pa > target_pa || aligned_end_pa <= target_pa {
        return Err("materialized boot stage-2 span too small after alignment".to_owned());
    }

    let (output_va_start, output_va_end, final_start_pa, final_end_pa, output_phys_start) =
        if is_tlb_target {
            let (va_s, va_e, pa_s, pa_e) = derive_tlb_contiguous_span(
                &tlb_entries,
                status_at_transfer,
                entry_hi_at_transfer,
                target_va,
                target_pa as u32,
                aligned_start_pa as u32,
                aligned_end_pa as u32,
            )
            .ok_or_else(|| {
                format!(
                    "failed to derive contiguous TLB-mapped span around 0x{target_va:08x} (phys 0x{target_pa:08x})"
                )
            })?;
            if va_s < boot_va_end && boot_va_start < va_e {
                return Err("TLB-mapped stage-2 VA span overlaps boot VA span".to_owned());
            }
            (va_s, va_e, pa_s as usize, pa_e as usize, Some(pa_s))
        } else {
            (
                RDRAM_KSEG0_START + aligned_start_pa as u32,
                RDRAM_KSEG0_START + aligned_end_pa as u32,
                aligned_start_pa,
                aligned_end_pa,
                None,
            )
        };

    let output_len = final_end_pa - final_start_pa;
    if output_len > MAX_STAGE2_OUTPUT_BYTES {
        return Err(format!(
            "materialized boot stage-2 span {output_len} exceeds {MAX_STAGE2_OUTPUT_BYTES}-byte cap"
        ));
    }
    // Every single materialized byte must be proved initialized (un-tainted).
    if !(final_start_pa..final_end_pa).all(|pa| byte_bit(&init_mask, pa)) {
        return Err("materialized boot stage-2 span contains uninitialized/tainted bytes".to_owned());
    }

    let read_mem = Rdram::new(&mut rdram_backing);
    let output_bytes: Vec<u8> = (final_start_pa..final_end_pa)
        .map(|pa| read_mem.load_bu(0xffff_ffff_8000_0000 | (pa as u64)))
        .collect();

    Ok(SingleStage2Run {
        transfer_pc,
        target_va,
        output_va_start,
        output_va_end,
        output_phys_start,
        output_bytes,
        boot_tlb_complete,
        tlb_entries,
        status_at_transfer,
        entry_hi_at_transfer,
    })
}

fn run_two_contrast_boot_stage2(
    rom: &NormalizedRom,
    boot_va_start: u32,
    boot_va_end: u32,
    entry_pc: u32,
    expected_transfer: Option<(u32, u32)>,
) -> Result<SingleStage2Run, String> {
    std::thread::scope(|scope| {
        match scope
            .spawn(|| {
                let run_a = run_single_boot_stage2(
                    rom,
                    boot_va_start,
                    boot_va_end,
                    entry_pc,
                    expected_transfer,
                    0x55,
                )?;
                let run_b = run_single_boot_stage2(
                    rom,
                    boot_va_start,
                    boot_va_end,
                    entry_pc,
                    Some((run_a.transfer_pc, run_a.target_va)),
                    0xaa,
                )?;
                if run_a != run_b {
                    return Err(
                        "boot stage-2 self-materialization depended on uninitialized register or RDRAM state"
                            .to_owned(),
                    );
                }
                Ok(run_a)
            })
            .join()
        {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// Pure, content-addressed re-derivation of `BootStage2SelfMaterializeV1`.
pub(crate) fn evaluate_boot_stage2_self_materialize_v1(
    rom: &NormalizedRom,
    params: BootStage2SelfMaterializeParams,
) -> Result<Vec<u8>, String> {
    if !params.boot_va_start.is_multiple_of(4)
        || !params.boot_va_end.is_multiple_of(4)
        || params.boot_va_start >= params.boot_va_end
        || !params.entry_pc.is_multiple_of(4)
        || params.entry_pc < params.boot_va_start
        || params.entry_pc >= params.boot_va_end
        || !params.transfer_pc.is_multiple_of(4)
        || params.transfer_pc < params.boot_va_start
        || params.transfer_pc >= params.boot_va_end
        || !params.target_va.is_multiple_of(4)
        || !params.output_va_start.is_multiple_of(4)
        || !params.output_va_end.is_multiple_of(4)
        || params.output_va_start >= params.output_va_end
    {
        return Err("invalid BootStage2SelfMaterializeV1 parameters".to_owned());
    }
    let out_len = (params.output_va_end - params.output_va_start) as usize;
    if out_len > MAX_STAGE2_OUTPUT_BYTES {
        return Err(format!(
            "output length {out_len} exceeds {MAX_STAGE2_OUTPUT_BYTES}-byte cap"
        ));
    }
    let run = run_two_contrast_boot_stage2(
        rom,
        params.boot_va_start,
        params.boot_va_end,
        params.entry_pc,
        Some((params.transfer_pc, params.target_va)),
    )?;
    match params.output_phys_start {
        None => {
            if run.output_phys_start.is_some()
                || params.target_va < params.output_va_start
                || params.target_va >= params.output_va_end
            {
                return Err("direct-mapped BootStage2SelfMaterializeV1 parameters mismatch".to_owned());
            }
            if params.output_va_start < run.output_va_start
                || params.output_va_end > run.output_va_end
            {
                return Err(format!(
                    "requested output [0x{:08x},0x{:08x}) outside materialized [0x{:08x},0x{:08x})",
                    params.output_va_start,
                    params.output_va_end,
                    run.output_va_start,
                    run.output_va_end
                ));
            }
            let slice_start = (params.output_va_start - run.output_va_start) as usize;
            let slice_end = (params.output_va_end - run.output_va_start) as usize;
            Ok(run.output_bytes[slice_start..slice_end].to_vec())
        }
        Some(req_phys_start) => {
            if !run.boot_tlb_complete {
                return Err("TLB-mapped BootStage2SelfMaterializeV1 lacks complete 32-entry TLB".to_owned());
            }
            let req_phys_end = req_phys_start
                .checked_add(out_len as u32)
                .ok_or_else(|| "TLB-mapped output physical end overflow".to_owned())?;
            if req_phys_start < run.phys_start() || req_phys_end > run.phys_end() {
                return Err(format!(
                    "requested physical span [0x{req_phys_start:08x},0x{req_phys_end:08x}) outside materialized [0x{:08x},0x{:08x})",
                    run.phys_start(),
                    run.phys_end()
                ));
            }
            if !verify_tlb_span_exact(
                &run.tlb_entries,
                run.status_at_transfer,
                run.entry_hi_at_transfer,
                params.output_va_start,
                params.output_va_end,
                req_phys_start,
            ) {
                return Err(format!(
                    "boot TLB does not map [0x{:08x},0x{:08x}) -> phys 0x{req_phys_start:08x}",
                    params.output_va_start, params.output_va_end
                ));
            }
            let slice_start = (req_phys_start - run.phys_start()) as usize;
            let slice_end = (req_phys_end - run.phys_start()) as usize;
            Ok(run.output_bytes[slice_start..slice_end].to_vec())
        }
    }
}

/// Collect authoritative outgoing KSEG0/KUSEG/KSEG2 transfer targets leaving
/// `boot` (`Call`, `Tail`, or exhaustive `ResolvedIndirect`).
fn boot_outgoing_external_transfers(
    boot_bytes: &[u8],
    boot_va_start: u32,
    boot_va_end: u32,
    entry_pc: u32,
) -> Option<BTreeMap<u32, BTreeSet<u32>>> {
    let boot_roots =
        derive_boot_authority_roots(boot_bytes, boot_va_start, boot_va_end, entry_pc)?;
    let closure = build_cfg_value_set_closed(BOOT_BANK, boot_bytes, boot_va_start, &boot_roots);
    let mut transfers: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    let mut record = |site_pc: u32, target: u32| {
        let valid_target_seg = (RDRAM_KSEG0_START..RDRAM_KSEG0_END).contains(&target)
            || is_tlb_mapped_code_va(target);
        if target.is_multiple_of(4)
            && valid_target_seg
            && !(boot_va_start <= target && target < boot_va_end)
        {
            transfers.entry(site_pc).or_default().insert(target);
        }
    };

    for block in &closure.cfg.blocks {
        let Some(site_pc) = block.end_va.checked_sub(8) else {
            continue;
        };
        if site_pc < block.start_va {
            continue;
        }
        match &block.terminator {
            BlockTerminator::Call { target, .. } | BlockTerminator::Tail { target } => {
                record(site_pc, *target);
            }
            BlockTerminator::ResolvedIndirect { targets, .. } => {
                let exhaustive = closure
                    .indirect
                    .iter()
                    .find(|res| res.site_pc == site_pc)
                    .is_some_and(|res| res.state == IndirectProofState::Exhaustive);
                if exhaustive {
                    for &target in targets {
                        record(site_pc, target);
                    }
                }
            }
            _ => {}
        }
    }
    Some(transfers)
}

fn collect_tlb_outgoing_targets(
    closure: &crate::resolve::ClosureResult,
    va_start: u32,
    va_end: u32,
) -> Vec<u32> {
    let mut targets = BTreeSet::new();
    let mut record = |target: u32| {
        if target.is_multiple_of(4)
            && is_tlb_mapped_code_va(target)
            && !(va_start <= target && target < va_end)
        {
            targets.insert(target);
        }
    };
    for block in &closure.cfg.blocks {
        let Some(site_pc) = block.end_va.checked_sub(8) else {
            continue;
        };
        if site_pc < block.start_va {
            continue;
        }
        match &block.terminator {
            BlockTerminator::Call { target, .. } | BlockTerminator::Tail { target } => {
                record(*target);
            }
            BlockTerminator::ResolvedIndirect { targets: list, .. } => {
                let exhaustive = closure
                    .indirect
                    .iter()
                    .find(|res| res.site_pc == site_pc)
                    .is_some_and(|res| res.state == IndirectProofState::Exhaustive);
                if exhaustive {
                    for &target in list {
                        record(target);
                    }
                }
            }
            _ => {}
        }
    }
    targets.into_iter().collect()
}

/// Discover and admit a cold self-materialized boot stage-2 image (direct-mapped
/// KSEG0 or TLB-mapped KUSEG/KSEG2) when `boot` transfers to an unmapped address
/// and pure two-run contrasting execution proves the materialized bytes (and any
/// complete 32-entry TLB mapping) deterministically from ROM bytes.
pub fn admit_boot_stage2_evaluated_overlays_v1(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    boot: BootRomSpan,
    boot_executed_max_pa: Option<u32>,
) -> Result<BootStage2AdmissionV1, String> {
    let Some(boot_len) = boot.va_end.checked_sub(boot.va_start) else {
        return Ok(BootStage2AdmissionV1::empty());
    };
    if boot_len == 0
        || boot_len > BOOT_COPY_SIZE
        || boot.rom_start != BOOT_COPY_ROM_START
        || !boot.va_start.is_multiple_of(4)
        || !boot.va_end.is_multiple_of(4)
    {
        return Ok(BootStage2AdmissionV1::empty());
    }
    let Some(boot_bytes) = rom.bytes.get(boot.rom_start as usize..boot.rom_end as usize) else {
        return Ok(BootStage2AdmissionV1::empty());
    };
    if boot_bytes.len() as u32 != boot_len {
        return Ok(BootStage2AdmissionV1::empty());
    }
    let entry_pc = Ipl3Build::identify(&rom.bytes)
        .checked_effective_boot_entry(rom.header.entry_point)
        .unwrap_or(rom.header.entry_point);
    if !entry_pc.is_multiple_of(4) || entry_pc < boot.va_start || entry_pc >= boot.va_end {
        return Ok(BootStage2AdmissionV1::empty());
    }

    // Fast pre-check: only run the deterministic boot evaluator when `boot`
    // has at least one authoritative transfer targeting KSEG0/KUSEG/KSEG2 outside `boot`.
    let Some(external_transfers) =
        boot_outgoing_external_transfers(boot_bytes, boot.va_start, boot.va_end, entry_pc)
    else {
        return Ok(BootStage2AdmissionV1::empty());
    };
    if external_transfers.is_empty() {
        return Ok(BootStage2AdmissionV1::empty());
    }

    let Ok(run) = run_two_contrast_boot_stage2(rom, boot.va_start, boot.va_end, entry_pc, None)
    else {
        return Ok(BootStage2AdmissionV1::empty());
    };

    // Require that `boot`'s own static authority CFG corroborates this exact
    // `(transfer_pc, target_va)` pair and that no other external transfer site
    // in `boot` also targets the same materialized span (e.g. a multi-load
    // slot-swapping loader whose later transfer loads a different generation).
    if !external_transfers
        .get(&run.transfer_pc)
        .is_some_and(|targets| targets.contains(&run.target_va))
    {
        return Ok(BootStage2AdmissionV1::empty());
    }
    let has_other_transfer_into_span = external_transfers.iter().any(|(&site_pc, targets)| {
        site_pc != run.transfer_pc
            && targets
                .iter()
                .any(|&va| run.output_va_start <= va && va < run.output_va_end)
    });
    if has_other_transfer_into_span {
        return Ok(BootStage2AdmissionV1::empty());
    }

    let Some(boot_phys) = direct_mapped_physical_span(boot.va_start, boot.va_end) else {
        return Ok(BootStage2AdmissionV1::empty());
    };
    let stage_phys = run.phys_start()..run.phys_end();

    // Verify that the materialized stage-2 entry block itself decodes cleanly
    // with nonzero code. Whole-binary `cfg_blocks_decode_cleanly` is not
    // required here because two-run contrast execution has already proven the
    // exact materialized bytes and real N64 binaries frequently place rodata
    // immediately after a non-returning `jal main`.
    let stage_roots = derive_boot_authority_roots(
        &run.output_bytes,
        run.output_va_start,
        run.output_va_end,
        run.target_va,
    )
    .unwrap_or_else(|| vec![run.target_va]);
    let stage_closure = build_cfg_value_set_closed(
        "boot_stage2_probe",
        &run.output_bytes,
        run.output_va_start,
        &stage_roots,
    );
    let entry_block_valid = stage_closure
        .cfg
        .blocks
        .iter()
        .find(|b| b.start_va == run.target_va)
        .is_some_and(|b| {
            !matches!(
                b.terminator,
                BlockTerminator::InvalidInstruction { .. }
                    | BlockTerminator::MissingDelaySlot { .. }
                    | BlockTerminator::ProhibitedDelaySlot { .. }
                    | BlockTerminator::RanOffEnd
            ) && (b.start_va..b.end_va).step_by(4).any(|va| {
                let off = (va - run.output_va_start) as usize;
                read_u32_be(&run.output_bytes, off).is_some_and(|w| w != 0)
            })
        });
    if !entry_block_valid {
        return Ok(BootStage2AdmissionV1::empty());
    }

    // Bound immutable digested `.text` so mutable `.data` at the tail of the
    // decompressed stage-2 image does not self-invalidate on runtime writes,
    // while covering every statically proven code word in the stage-2 CFG.
    let heuristic_text_end =
        compute_single_blob_text_end(run.output_va_start, &run.output_bytes)
            .unwrap_or(run.output_va_end);
    let max_cfg_end = stage_closure
        .cfg
        .word_class
        .iter()
        .filter_map(|(&va, &class)| {
            (class == WordClass::ProvenCode).then_some(va.saturating_add(4))
        })
        .max()
        .unwrap_or(run.target_va.saturating_add(4));
    let text_end = heuristic_text_end
        .max(max_cfg_end)
        .min(run.output_va_end);
    if !(run.output_va_start <= run.target_va && run.target_va < text_end) {
        return Ok(BootStage2AdmissionV1::empty());
    }

    // Verify physical disjointness from resident `boot`, trimming `boot`'s
    // unexecuted stale tail only when strictly validated.
    let boot_trim_va_end =
        if stage_phys.start < boot_phys.end && boot_phys.start < stage_phys.end {
            // Tail-trimming is only defined for direct-mapped KSEG0 stage-2
            // images sitting at the upper tail of `boot`.
            if run.output_phys_start.is_some() {
                return Ok(BootStage2AdmissionV1::empty());
            }
            let split = run.output_va_start;
            if !(boot.va_start < split && split < boot.va_end) {
                return Ok(BootStage2AdmissionV1::empty());
            }
            let slice = OverlaySlice {
                va_start: run.output_va_start,
                bytes: &run.output_bytes[..(text_end - run.output_va_start) as usize],
            };
            if validate_static_boot_tail_trim(
                rom,
                facts,
                boot,
                split,
                &[slice],
                boot_executed_max_pa,
            )
            .is_err()
            {
                return Ok(BootStage2AdmissionV1::empty());
            }
            Some(split)
        } else {
            None
        };

    // Re-evaluate through the canonical content-addressed receipt path.
    let stage_bank = format!("evaluated_boot_stage2_{:08x}", run.target_va);
    let rom_len = u32::try_from(rom.bytes.len()).map_err(|_| "ROM exceeds u32".to_owned())?;
    let source = MaterializedImageSourceV1 {
        rom_space: RomAddressSpace::Physical,
        rom_start: 0,
        rom_end: rom_len,
        cursor: 0,
    };
    let evaluator = MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
        boot_va_start: boot.va_start,
        boot_va_end: boot.va_end,
        entry_pc,
        transfer_pc: run.transfer_pc,
        target_va: run.target_va,
        output_va_start: run.output_va_start,
        output_va_end: run.output_va_end,
        output_phys_start: run.output_phys_start,
    };
    let out_len = (run.output_va_end - run.output_va_start) as usize;
    let image = evaluate_materialized_image_v1(
        rom,
        facts,
        &source,
        &evaluator,
        MaterializedImageLimitsV1 {
            max_source_bytes: rom.bytes.len(),
            max_streams: 1,
            max_stream_output_bytes: out_len,
            max_aggregate_output_bytes: out_len,
            ..Default::default()
        },
    )
    .map_err(|error| format!("evaluating {stage_bank}: {error}"))?;

    let effective_boot_end = boot_trim_va_end.unwrap_or(boot.va_end);
    let effective_boot_len = (effective_boot_end - boot.va_start) as usize;
    let caller_digest = format!("{:x}", Sha256::digest(&boot_bytes[..effective_boot_len]));

    let fact = facts.insert(Fact::EvaluatedImage {
        bank: stage_bank.clone(),
        va_start: run.output_va_start,
        va_end: run.output_va_end,
        receipt: image.receipt().clone(),
    });
    facts
        .conclude(
            format!("bank:{stage_bank}"),
            ProofState::Proven,
            vec![fact],
            "boot_stage2_self_materialize_v1",
        )
        .map_err(|error| error.to_string())?;

    let primary_text_sha = format!(
        "{:x}",
        Sha256::digest(&image.bytes()[..(text_end - run.output_va_start) as usize])
    );
    let stage = EvaluatedOverlayV1 {
        bank: stage_bank.clone(),
        caller: BOOT_BANK.to_owned(),
        caller_digest,
        start: run.output_va_start,
        text_end,
        bss_end: run.output_va_end,
        image,
    };
    let mut stages = vec![stage];

    // If a direct-mapped KSEG0 stage-2 image has an active complete 32-entry
    // boot TLB that aliases the materialized stage-2 physical span into KUSEG /
    // KSEG2 AND the stage-2 CFG transfers into that TLB-mapped alias, admit the
    // TLB-mapped companion view over the exact same physical RDRAM span.
    if run.output_phys_start.is_none() && run.boot_tlb_complete {
        let alias_targets =
            collect_tlb_outgoing_targets(&stage_closure, run.output_va_start, run.output_va_end);
        let mut admitted_alias_spans: Vec<(u32, u32)> = Vec::new();
        for alias_target in alias_targets {
            if admitted_alias_spans
                .iter()
                .any(|&(s, e)| s <= alias_target && alias_target < e)
            {
                continue;
            }
            let Some(alias_target_pa) = translate_boot_tlb_va(
                &run.tlb_entries,
                run.status_at_transfer,
                run.entry_hi_at_transfer,
                alias_target,
            ) else {
                continue;
            };
            if !(stage_phys.start <= alias_target_pa && alias_target_pa < stage_phys.end) {
                continue;
            }
            let Some((alias_va_start, alias_va_end, alias_phys_start, alias_phys_end)) =
                derive_tlb_contiguous_span(
                    &run.tlb_entries,
                    run.status_at_transfer,
                    run.entry_hi_at_transfer,
                    alias_target,
                    alias_target_pa,
                    stage_phys.start,
                    stage_phys.end,
                )
            else {
                continue;
            };
            if alias_va_start < boot.va_end && boot.va_start < alias_va_end {
                continue;
            }
            if alias_va_start < run.output_va_end && run.output_va_start < alias_va_end {
                continue;
            }
            let rel_start = (alias_phys_start - stage_phys.start) as usize;
            let rel_end = (alias_phys_end - stage_phys.start) as usize;
            let alias_bytes = &run.output_bytes[rel_start..rel_end];
            let alias_roots = derive_boot_authority_roots(
                alias_bytes,
                alias_va_start,
                alias_va_end,
                alias_target,
            )
            .unwrap_or_else(|| vec![alias_target]);
            let alias_closure = build_cfg_value_set_closed(
                "boot_stage2_tlb_alias_probe",
                alias_bytes,
                alias_va_start,
                &alias_roots,
            );
            let alias_entry_ok = alias_closure
                .cfg
                .blocks
                .iter()
                .find(|b| b.start_va == alias_target)
                .is_some_and(|b| {
                    !matches!(
                        b.terminator,
                        BlockTerminator::InvalidInstruction { .. }
                            | BlockTerminator::MissingDelaySlot { .. }
                            | BlockTerminator::ProhibitedDelaySlot { .. }
                            | BlockTerminator::RanOffEnd
                    ) && (b.start_va..b.end_va).step_by(4).any(|va| {
                        let off = (va - alias_va_start) as usize;
                        read_u32_be(alias_bytes, off).is_some_and(|w| w != 0)
                    })
                });
            if !alias_entry_ok {
                continue;
            }
            let alias_heuristic_text_end =
                compute_single_blob_text_end(alias_va_start, alias_bytes)
                    .unwrap_or(alias_va_end);
            let alias_max_cfg_end = alias_closure
                .cfg
                .word_class
                .iter()
                .filter_map(|(&va, &class)| {
                    (class == WordClass::ProvenCode).then_some(va.saturating_add(4))
                })
                .max()
                .unwrap_or(alias_target.saturating_add(4));
            let alias_text_end = alias_heuristic_text_end
                .max(alias_max_cfg_end)
                .min(alias_va_end);
            if !(alias_va_start <= alias_target && alias_target < alias_text_end) {
                continue;
            }
            let alias_bank = format!("evaluated_boot_stage2_tlb_{:08x}", alias_va_start);
            let alias_evaluator = MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                boot_va_start: boot.va_start,
                boot_va_end: boot.va_end,
                entry_pc,
                transfer_pc: run.transfer_pc,
                target_va: run.target_va,
                output_va_start: alias_va_start,
                output_va_end: alias_va_end,
                output_phys_start: Some(alias_phys_start),
            };
            let alias_out_len = (alias_va_end - alias_va_start) as usize;
            let alias_image = evaluate_materialized_image_v1(
                rom,
                facts,
                &source,
                &alias_evaluator,
                MaterializedImageLimitsV1 {
                    max_source_bytes: rom.bytes.len(),
                    max_streams: 1,
                    max_stream_output_bytes: alias_out_len,
                    max_aggregate_output_bytes: alias_out_len,
                    ..Default::default()
                },
            )
            .map_err(|error| format!("evaluating {alias_bank}: {error}"))?;
            let alias_fact = facts.insert(Fact::EvaluatedImage {
                bank: alias_bank.clone(),
                va_start: alias_va_start,
                va_end: alias_va_end,
                receipt: alias_image.receipt().clone(),
            });
            facts
                .conclude(
                    format!("bank:{alias_bank}"),
                    ProofState::Proven,
                    vec![alias_fact],
                    "boot_stage2_self_materialize_v1",
                )
                .map_err(|error| error.to_string())?;
            admitted_alias_spans.push((alias_va_start, alias_va_end));
            stages.push(EvaluatedOverlayV1 {
                bank: alias_bank,
                caller: stage_bank.clone(),
                caller_digest: primary_text_sha.clone(),
                start: alias_va_start,
                text_end: alias_text_end,
                bss_end: alias_va_end,
                image: alias_image,
            });
        }
    }

    Ok(BootStage2AdmissionV1 {
        stages,
        boot_trim_va_end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT_VA: u32 = 0x8030_0000;
    const STAGE2_VA: u32 = 0x8000_0400;
    const STAGE2_ROM_OFF: u32 = 0x0010_2000;
    const NOP: u32 = 0x0000_0000;
    const JR_RA: u32 = 0x03e0_0008;

    fn i_type(op: u32, rs: u32, rt: u32, imm: i16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
    }

    fn j_type(op: u32, target_va: u32) -> u32 {
        (op << 26) | ((target_va >> 2) & 0x03ff_ffff)
    }

    fn r_type(rs: u32, rt: u32, rd: u32, shamt: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | (shamt << 6) | funct
    }

    fn lui(rt: u32, imm: u16) -> u32 {
        i_type(0x0f, 0, rt, imm as i16)
    }

    fn ori(rt: u32, rs: u32, imm: u16) -> u32 {
        i_type(0x0d, rs, rt, imm as i16)
    }

    fn emit_const(out: &mut Vec<u32>, reg: u32, val: u32) {
        out.push(lui(reg, (val >> 16) as u16));
        out.push(ori(reg, reg, (val & 0xffff) as u16));
    }

    fn build_synthetic_rom(boot_words: &[u32], stage2_words: &[u32]) -> (NormalizedRom, FactDb, BootRomSpan) {
        let mut rom = vec![0u8; 0x0010_4000];
        // Valid big-endian N64 header (magic + entry point).
        rom[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom[8..12].copy_from_slice(&BOOT_VA.to_be_bytes());
        for (idx, &w) in boot_words.iter().enumerate() {
            let off = BOOT_COPY_ROM_START as usize + idx * 4;
            rom[off..off + 4].copy_from_slice(&w.to_be_bytes());
        }
        for (idx, &w) in stage2_words.iter().enumerate() {
            let off = STAGE2_ROM_OFF as usize + idx * 4;
            rom[off..off + 4].copy_from_slice(&w.to_be_bytes());
        }
        let norm = crate::normalize(&rom).expect("valid synthetic ROM");
        let boot_span = BootRomSpan {
            rom_start: BOOT_COPY_ROM_START,
            rom_end: BOOT_COPY_ROM_START + BOOT_COPY_SIZE,
            va_start: BOOT_VA,
            va_end: BOOT_VA + BOOT_COPY_SIZE,
        };
        let mut db = FactDb::new();
        let mapping = db.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: boot_span.rom_start,
            rom_end: boot_span.rom_end,
            va_start: boot_span.va_start,
            va_end: boot_span.va_end,
        });
        db.conclude(
            format!("bank:{BOOT_BANK}"),
            ProofState::Proven,
            vec![mapping],
            "synthetic_boot",
        )
        .expect("conclude boot");
        (norm, db, boot_span)
    }

    #[test]
    fn raw_pi_dma_pif_ram_and_non_returning_jal_rodata_admits_and_rederives() {
        // Boot stub:
        // 1. One-shot trampoline at BOOT_VA jumps to BOOT_VA + 0x20.
        // 2. Touches PIF RAM 0xBFC0_07FC (write 8, read back).
        // 3. Overwrites its own already-executed trampoline at BOOT_VA (never re-fetched).
        // 4. Performs raw PI_WR_LEN DMA of stage-2 from ROM 0x0010_2000 to 0x8000_0400,
        //    polling PI_STATUS (0xA460_0010) until idle.
        // 5. Transfers via `jalr $t9` to 0x8000_0400.
        let mut boot = vec![NOP; 0x80];
        boot[0] = j_type(0x02, BOOT_VA + 0x20);
        boot[1] = NOP;

        let mut body = Vec::new();
        // PIF RAM write + readback at 0xBFC0_07FC.
        emit_const(&mut body, 8, 0xbfc0_07fc);
        body.push(ori(9, 0, 8));
        body.push(i_type(0x2b, 8, 9, 0)); // sw $t1, 0($t0)
        body.push(i_type(0x23, 8, 10, 0)); // lw $t2, 0($t0)

        // Overwrite one-shot trampoline word at BOOT_VA (never fetched again).
        emit_const(&mut body, 8, BOOT_VA);
        body.push(i_type(0x2b, 8, 0, 0)); // sw $zero, 0($t0)

        // Raw PI DMA: DRAM=0x0000_0400, CART=0x1010_2000, WR_LEN=0x3f (64 bytes).
        emit_const(&mut body, 8, 0xa460_0000);
        emit_const(&mut body, 9, 0x0000_0400);
        body.push(i_type(0x2b, 8, 9, 0x00)); // PI_DRAM_ADDR
        emit_const(&mut body, 9, 0x1000_0000 + STAGE2_ROM_OFF);
        body.push(i_type(0x2b, 8, 9, 0x04)); // PI_CART_ADDR
        body.push(ori(9, 0, 0x003f));
        body.push(i_type(0x2b, 8, 9, 0x0c)); // PI_WR_LEN (64 bytes)

        // Poll PI_STATUS bit 0.
        let poll_idx = body.len();
        body.push(i_type(0x23, 8, 10, 0x10)); // lw $t2, 0x10($t0)
        body.push(i_type(0x0c, 10, 10, 3)); // andi $t2, $t2, 3
        let branch_off = (poll_idx as i32 - (body.len() as i32 + 1)) as i16;
        body.push(i_type(0x05, 10, 0, branch_off)); // bne $t2, $zero, poll
        body.push(NOP);

        // Transfer to STAGE2_VA via jalr $t9.
        emit_const(&mut body, 25, STAGE2_VA);
        body.push(r_type(25, 0, 31, 0, 0x09)); // jalr $ra, $t9
        body.push(NOP);

        boot[8..8 + body.len()].copy_from_slice(&body);

        // Stage-2: non-returning `jal STAGE2_VA + 0x20; nop` followed immediately
        // by an invalid rodata word `0x1c1c_1c1c` at +0x08, and clean target at +0x20.
        let mut stage2 = vec![NOP; 16];
        stage2[0] = j_type(0x03, STAGE2_VA + 0x20); // jal
        stage2[1] = NOP;
        stage2[2] = 0x1c1c_1c1c; // non-MIPS rodata after non-returning jal
        stage2[8] = i_type(0x09, 0, 2, 42); // addiu $v0, $zero, 42
        stage2[9] = JR_RA;
        stage2[10] = NOP;

        let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &stage2);
        let admission = admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None)
            .expect("admission must not error");
        assert_eq!(admission.boot_trim_va_end, None);
        assert_eq!(admission.stages.len(), 1);
        let stage = &admission.stages[0];
        assert_eq!(stage.start, STAGE2_VA);
        assert!(stage.text_end >= STAGE2_VA + 0x2c);
        assert!(matches!(
            stage.image.receipt().evaluator,
            MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                target_va: STAGE2_VA,
                ..
            }
        ));

        // Canonical receipt re-evaluation reproduces byte-identical bytes and SHA-256.
        let reeval = evaluate_materialized_image_v1(
            &rom,
            &db,
            &stage.image.receipt().source,
            &stage.image.receipt().evaluator,
            MaterializedImageLimitsV1 {
                max_source_bytes: rom.bytes.len(),
                max_streams: 1,
                max_stream_output_bytes: stage.image.bytes().len(),
                max_aggregate_output_bytes: stage.image.bytes().len(),
                ..Default::default()
            },
        )
        .expect("re-evaluation must succeed");
        assert_eq!(reeval.bytes(), stage.image.bytes());
        assert_eq!(
            reeval.receipt().output_sha256,
            stage.image.receipt().output_sha256
        );
    }

    #[test]
    fn boot_stage2_fails_closed_on_contrast_dependence_smc_rdram_to_cart_and_vi_poll() {
        // 1. Contrast-fill dependence: copies uninitialized RDRAM (0x8008_0000) into STAGE2_VA.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0x8008_0000);
            boot.push(i_type(0x23, 8, 9, 0)); // lw $t1, 0($t0) -> 0x00000000 vs 0x5a5a5a5a
            emit_const(&mut boot, 10, STAGE2_VA);
            boot.push(i_type(0x2b, 10, 9, 0)); // sw $t1, 0($t2)
            boot.push(r_type(10, 0, 31, 0, 0x09)); // jalr $t2
            boot.push(NOP);
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &[]);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(admission.stages.is_empty());
        }

        // 2. Self-modifying boot code: overwrites a boot word and then fetches it.
        {
            let mut boot = vec![NOP; 32];
            let mut body = Vec::new();
            emit_const(&mut body, 8, BOOT_VA + 0x40);
            body.push(i_type(0x2b, 8, 0, 0)); // sw $zero, 0($t0)
            body.push(j_type(0x02, BOOT_VA + 0x40)); // jumps into modified boot word
            body.push(NOP);
            boot[..body.len()].copy_from_slice(&body);
            // Also keep an external transfer in boot CFG so the pre-check passes.
            let mut tail = Vec::new();
            emit_const(&mut tail, 25, STAGE2_VA);
            tail.push(r_type(25, 0, 31, 0, 0x09));
            tail.push(NOP);
            boot[16..16 + tail.len()].copy_from_slice(&tail);
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &[]);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(admission.stages.is_empty());
        }

        // 3. RDRAM-to-cartridge DMA (`PI_RD_LEN` 0xA460_0008) fails closed.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0xa460_0000);
            emit_const(&mut boot, 9, 0x0000_0400);
            boot.push(i_type(0x2b, 8, 9, 0x00));
            emit_const(&mut boot, 9, 0x1000_0000 + STAGE2_ROM_OFF);
            boot.push(i_type(0x2b, 8, 9, 0x04));
            boot.push(ori(9, 0, 0x000f));
            boot.push(i_type(0x2b, 8, 9, 0x08)); // PI_RD_LEN (forbidden)
            emit_const(&mut boot, 25, STAGE2_VA);
            boot.push(r_type(25, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &[]);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(admission.stages.is_empty());
        }

        // 4. VI scanline polling (`VI_CURRENT` 0xA440_0010) fails closed.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0xa440_0010);
            boot.push(i_type(0x23, 8, 9, 0)); // lw $t1, 0($t0) -> VI_CURRENT fault
            emit_const(&mut boot, 25, STAGE2_VA);
            boot.push(r_type(25, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &[]);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(admission.stages.is_empty());
        }

        // 5. Masked uninitialized RDRAM read (`lw uninit; andi 1; or`) fails closed
        //    even though fills with matching low bit would otherwise agree.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0x8008_0000);
            boot.push(i_type(0x23, 8, 9, 0)); // lw $t1, 0($t0) (uninitialized RDRAM)
            boot.push(i_type(0x0c, 9, 9, 1)); // andi $t1, $t1, 1
            emit_const(&mut boot, 11, 0x2402_002a); // addiu $v0, $zero, 42
            boot.push(r_type(11, 9, 11, 0, 0x25)); // or $t3, $t3, $t1 (taints $t3)
            emit_const(&mut boot, 10, STAGE2_VA);
            boot.push(i_type(0x2b, 10, 11, 0)); // sw $t3, 0($t2)
            emit_const(&mut boot, 12, JR_RA);
            boot.push(i_type(0x2b, 10, 12, 4)); // sw jr $ra, 4($t2)
            boot.push(i_type(0x2b, 10, 0, 8)); // sw nop, 8($t2)
            boot.push(r_type(10, 0, 31, 0, 0x09)); // jalr $t2
            boot.push(NOP);
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &[]);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(
                admission.stages.is_empty(),
                "masked uninitialized RDRAM read must fail closed"
            );
        }

        // 6. Cartridge ROM store fails closed.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0xb000_1000);
            boot.push(i_type(0x2b, 8, 0, 0)); // sw $zero, 0(cart) -> fault
            emit_const(&mut boot, 25, STAGE2_VA);
            boot.push(r_type(25, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &[]);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(admission.stages.is_empty());
        }

        // 7. B2a: Taken branch-likely with `+1` offset (`beql $zero, $zero, +1`)
        //    lands at `pc + 8` AFTER executing its delay slot. A delay-slot load
        //    from unwritten RDRAM masked with `(word & 3) < 3` (which evaluates
        //    to 1 under both `0x55` and `0xaa` contrast fills) must still
        //    propagate taint and fail closed.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0x8008_0000);
            boot.push(ori(9, 0, 0)); // $t1 starts initialized!
            boot.push(i_type(0x14, 0, 0, 1)); // beql $zero, $zero, +1 (taken -> pc + 8)
            boot.push(i_type(0x23, 8, 9, 0)); // delay slot: lw $t1, 0($t0) (unwritten RDRAM)
            boot.push(i_type(0x0c, 9, 9, 3)); // andi $t1, $t1, 3 (1 under 0x55, 2 under 0xaa)
            boot.push(i_type(0x0b, 9, 9, 3)); // sltiu $t1, $t1, 3 (1 under BOTH 0x55 and 0xaa)
            emit_const(&mut boot, 11, 0x2402_002a); // addiu $v0, $zero, 42
            boot.push(r_type(11, 9, 11, 0, 0x25)); // or $t3, $t3, $t1 (taints $t3)
            emit_const(&mut boot, 10, STAGE2_VA);
            boot.push(i_type(0x2b, 10, 11, 0)); // sw $t3, 0($t2)
            emit_const(&mut boot, 12, JR_RA);
            boot.push(i_type(0x2b, 10, 12, 4));
            boot.push(i_type(0x2b, 10, 0, 8));
            boot.push(r_type(10, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &[]);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(
                admission.stages.is_empty(),
                "taken beql +1 delay-slot unwritten load must fail closed"
            );
        }

        // 8. B2b: Partial 32-bit COP1 write (`mtc1 $zero, $f0`) after 64-bit
        //    `ldc1` from unwritten RDRAM must keep `$f0`'s upper 32-bit word
        //    tainted so `dmfc1; dsrl32` masked with `(word & 3) < 3` fails closed.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0x8008_0000);
            boot.push(i_type(0x35, 8, 0, 0)); // ldc1 $f0, 0($t0) (unwritten 64-bit RDRAM)
            boot.push((0x11u32 << 26) | (0x04u32 << 21)); // mtc1 $zero, $f0 (writes low 32 bits only)
            boot.push((0x11u32 << 26) | (0x01u32 << 21) | (9u32 << 16)); // dmfc1 $t1, $f0
            boot.push(r_type(0, 9, 9, 0, 0x3e)); // dsrl32 $t1, $t1, 0 (exposes upper 32 bits)
            boot.push(i_type(0x0c, 9, 9, 3)); // andi $t1, $t1, 3
            boot.push(i_type(0x0b, 9, 9, 3)); // sltiu $t1, $t1, 3 (1 under both 0x55 and 0xaa)
            emit_const(&mut boot, 11, 0x2402_002a);
            boot.push(r_type(11, 9, 11, 0, 0x25)); // or $t3, $t3, $t1
            emit_const(&mut boot, 10, STAGE2_VA);
            boot.push(i_type(0x2b, 10, 11, 0));
            emit_const(&mut boot, 12, JR_RA);
            boot.push(i_type(0x2b, 10, 12, 4));
            boot.push(i_type(0x2b, 10, 0, 8));
            boot.push(r_type(10, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &[]);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(
                admission.stages.is_empty(),
                "partial 32-bit mtc1 after unwritten ldc1 must not clear upper-half taint"
            );
        }
    }

    #[test]
    fn consecutive_pi_wr_len_advances_latches_and_dma_spam_loop_hits_cumulative_cap() {
        // 1. Two consecutive `PI_WR_LEN` writes without rewriting `PI_DRAM_ADDR`
        //    or `PI_CART_ADDR` advance latches via `PiBlocks::addresses` so the
        //    second transfer appends the next 32 bytes right after the first 32.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0xa460_0000);
            emit_const(&mut boot, 9, 0x0000_0400);
            boot.push(i_type(0x2b, 8, 9, 0x00)); // PI_DRAM_ADDR = 0x400
            emit_const(&mut boot, 9, 0x1000_0000 + STAGE2_ROM_OFF);
            boot.push(i_type(0x2b, 8, 9, 0x04)); // PI_CART_ADDR = cart + STAGE2_ROM_OFF
            boot.push(ori(9, 0, 0x001f)); // 32 bytes
            boot.push(i_type(0x2b, 8, 9, 0x0c)); // 1st PI_WR_LEN -> [0x400, 0x420)
            boot.push(i_type(0x2b, 8, 9, 0x0c)); // 2nd PI_WR_LEN -> [0x420, 0x440)
            emit_const(&mut boot, 25, STAGE2_VA);
            boot.push(r_type(25, 0, 31, 0, 0x09));
            boot.push(NOP);

            let mut stage2 = vec![NOP; 16];
            stage2[0] = j_type(0x03, STAGE2_VA + 0x20); // calls into 2nd chunk
            stage2[1] = NOP;
            stage2[2] = JR_RA;
            stage2[8] = i_type(0x09, 0, 2, 77); // sits in 2nd 32-byte chunk (0x420)
            stage2[9] = JR_RA;
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &stage2);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert_eq!(admission.stages.len(), 1);
            let out = admission.stages[0].image.bytes();
            assert_eq!(out.len(), 64);
            assert_eq!(
                read_u32_be(out, 0x20),
                Some(i_type(0x09, 0, 2, 77)),
                "second PI_WR_LEN must advance PI latches to the next 32 bytes"
            );
        }

        // 2. Misaligned PI_DRAM_ADDR (`0x402`, dram & 7 == 2) follows `PiBlocks`
        //    geometry (drops first 2 bytes at 0x402..0x404 so 0x400..0x404 is
        //    not written/initialized) rather than blindly copying at 0x402.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0xa460_0000);
            emit_const(&mut boot, 9, 0x0000_0402); // misaligned dram & 7 == 2
            boot.push(i_type(0x2b, 8, 9, 0x00));
            emit_const(&mut boot, 9, 0x1000_0000 + STAGE2_ROM_OFF);
            boot.push(i_type(0x2b, 8, 9, 0x04));
            boot.push(ori(9, 0, 0x000f)); // 16 bytes -> PiBlocks writes 14 bytes at 0x402..0x410
            boot.push(i_type(0x2b, 8, 9, 0x0c));
            emit_const(&mut boot, 25, STAGE2_VA); // 0x8000_0400 was NOT written
            boot.push(r_type(25, 0, 31, 0, 0x09));
            boot.push(NOP);
            let stage2 = vec![i_type(0x09, 0, 2, 1), JR_RA, NOP, NOP];
            let (rom, mut db, boot_span) = build_synthetic_rom(&boot, &stage2);
            let admission =
                admit_boot_stage2_evaluated_overlays_v1(&rom, &mut db, boot_span, None).unwrap();
            assert!(admission.stages.is_empty());
        }

        // 3. Tight DMA-spam loop issuing repeated 1 MiB PI_WR_LEN transfers hits
        //    the cumulative DMA-byte cap immediately without excessive work.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0xa460_0000);
            emit_const(&mut boot, 10, 0x000f_ffff); // 1 MiB - 1
            emit_const(&mut boot, 11, 0x0000_0400);
            emit_const(&mut boot, 12, 0x1000_1000);
            // Loop forever issuing 1 MiB DMAs (must fail after 16 transfers = 16 MiB).
            let loop_idx = boot.len();
            boot.push(i_type(0x2b, 8, 11, 0x00)); // PI_DRAM_ADDR
            boot.push(i_type(0x2b, 8, 12, 0x04)); // PI_CART_ADDR
            boot.push(i_type(0x2b, 8, 10, 0x0c)); // PI_WR_LEN (1 MiB)
            let back = (loop_idx as i32 - (boot.len() as i32 + 1)) as i16;
            boot.push(i_type(0x04, 0, 0, back)); // beq $zero, $zero, loop
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &[]);
            let err = run_single_boot_stage2(
                &rom,
                boot_span.va_start,
                boot_span.va_end,
                BOOT_VA,
                None,
                0x55,
            )
            .expect_err("DMA-spam loop must hit cumulative DMA cap");
            assert!(
                err.contains("cumulative boot stage-2 PI DMA limit"),
                "unexpected error: {err}"
            );
        }
    }

    fn mfc0(rt: u32, cop0d: u32) -> u32 {
        (0x10 << 26) | (rt << 16) | (cop0d << 11)
    }

    fn mtc0(rt: u32, cop0d: u32) -> u32 {
        (0x10 << 26) | (0x04 << 21) | (rt << 16) | (cop0d << 11)
    }

    const TLBWI: u32 = 0x4200_0002;
    const TLBWR: u32 = 0x4200_0006;

    /// Emit a complete 32-slot boot TLB setup: slots `0..=30` parked invalid in
    /// KSEG0, slot `31` mapping `[0x0010_0000, 0x0020_0000) -> phys [0, 0x0010_0000)`
    /// via `PageMask = 0x001f_e000`, `EntryHi = 0`, `EntryLo0 = 1 (G=1, V=0)`,
    /// `EntryLo1 = 0x1f (PFN=0, C=3, D=1, V=1, G=1)`.
    fn emit_complete_kuseg_tlb_setup(
        out: &mut Vec<u32>,
        unmap_end_slot: u32,
        slot31_page_mask: u32,
        slot31_entry_hi: u32,
        slot31_entry_lo0: u32,
        slot31_entry_lo1: u32,
        restore_cold_entry_hi: bool,
    ) {
        // Save cold-reset EntryHi into $t0 ($8) if requested.
        if restore_cold_entry_hi {
            out.push(mfc0(8, 10));
        }
        // Park slots 0..=unmap_end_slot with PageMask=0, EntryHi=0x8000_0000, V=0.
        out.push(mtc0(0, 5)); // PageMask = 0
        out.push(lui(9, 0x8000)); // $t1 = 0x8000_0000
        out.push(mtc0(9, 10)); // EntryHi = 0x8000_0000
        out.push(mtc0(0, 2)); // EntryLo0 = 0
        out.push(mtc0(0, 3)); // EntryLo1 = 0
        emit_const(out, 4, unmap_end_slot); // $a0 = unmap_end_slot
        let loop_idx = out.len();
        out.push(mtc0(4, 0)); // Index = $a0
        out.push(NOP);
        out.push(TLBWI);
        out.push(NOP);
        let back = (loop_idx as i32 - (out.len() as i32 + 1)) as i16;
        out.push(i_type(0x05, 4, 0, back)); // bne $a0, $zero, loop
        out.push(i_type(0x09, 4, 4, -1)); // addiu $a0, $a0, -1

        // Map slot 31.
        emit_const(out, 4, 31);
        emit_const(out, 5, slot31_page_mask);
        emit_const(out, 6, slot31_entry_hi);
        emit_const(out, 10, slot31_entry_lo0);
        emit_const(out, 11, slot31_entry_lo1);
        out.push(mtc0(4, 0));
        out.push(mtc0(5, 5));
        out.push(mtc0(6, 10));
        out.push(mtc0(10, 2));
        out.push(mtc0(11, 3));
        out.push(NOP);
        out.push(TLBWI);
        out.push(NOP);
        if restore_cold_entry_hi {
            out.push(mtc0(8, 10));
        }
    }

    fn emit_pi_dma_stage2(out: &mut Vec<u32>, dram_phys: u32, rom_off: u32, byte_len: u32) {
        emit_const(out, 8, 0xa460_0000);
        emit_const(out, 9, dram_phys);
        emit_const(out, 10, 0x1000_0000 + rom_off);
        emit_const(out, 11, byte_len - 1);
        out.push(i_type(0x2b, 8, 9, 0x00)); // PI_DRAM_ADDR
        out.push(i_type(0x2b, 8, 10, 0x04)); // PI_CART_ADDR
        out.push(i_type(0x2b, 8, 11, 0x0c)); // PI_WR_LEN
    }

    #[test]
    fn admits_kuseg_tlb_mapped_stage2_and_verifies_runtime_tlb_catalog() {
        const KUSEG_TARGET: u32 = 0x0010_0400;
        let stage2_words = vec![
            i_type(0x09, 29, 29, -0x18), // addiu sp, sp, -0x18
            i_type(0x2b, 29, 31, 0x14),  // sw ra, 0x14(sp)
            i_type(0x09, 2, 0, 7),       // addiu v0, zero, 7
            i_type(0x23, 29, 31, 0x14),  // lw ra, 0x14(sp)
            JR_RA,
            i_type(0x09, 29, 29, 0x18),  // addiu sp, sp, 0x18
        ];
        let mut boot = Vec::new();
        emit_complete_kuseg_tlb_setup(
            &mut boot,
            30,
            0x001f_e000,
            0x0000_0000,
            0x0000_0001, // even invalid, Global=1
            0x0000_001f, // odd PFN=0, C=3, D=1, V=1, G=1
            true,        // restore cold-reset EntryHi to exercise 256-ASID proof
        );
        emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
        emit_const(&mut boot, 1, KUSEG_TARGET);
        boot.push(r_type(1, 0, 31, 0, 0x09)); // jalr $ra, $at
        boot.push(NOP);
        boot.push(JR_RA);
        boot.push(NOP);

        let (rom, mut facts, boot_span) = build_synthetic_rom(&boot, &stage2_words);
        let admission = admit_boot_stage2_evaluated_overlays_v1(&rom, &mut facts, boot_span, None)
            .expect("KUSEG stage-2 admission succeeds");
        assert_eq!(admission.stages.len(), 1);
        let stage = &admission.stages[0];
        assert_eq!(stage.bank, "evaluated_boot_stage2_00100400");
        assert_eq!(stage.start, KUSEG_TARGET);
        assert_eq!(stage.physical_span(), Some(0x0000_0400..0x0000_0400 + (stage2_words.len() * 4) as u32));
        assert!(matches!(
            stage.image.receipt().evaluator,
            MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                output_phys_start: Some(0x0000_0400),
                ..
            }
        ));
    }

    #[test]
    fn admits_kseg0_stage2_with_kuseg_tlb_alias_companion() {
        const KUSEG_HELPER: u32 = 0x0010_0418;
        let stage2_words = vec![
            // 0x8000_0400 (phys 0x400): call KUSEG alias 0x0010_0418 (phys 0x418) via jalr
            lui(1, (KUSEG_HELPER >> 16) as u16),
            ori(1, 1, (KUSEG_HELPER & 0xffff) as u16),
            r_type(1, 0, 31, 0, 0x09), // jalr $ra, $at
            NOP,
            JR_RA,
            NOP,
            // 0x8000_0418 / 0x0010_0418 (phys 0x418): leaf helper
            i_type(0x09, 2, 0, 42),
            JR_RA,
            NOP,
            NOP,
        ];
        let mut boot = Vec::new();
        emit_complete_kuseg_tlb_setup(
            &mut boot,
            30,
            0x001f_e000,
            0x0000_0000,
            0x0000_0001,
            0x0000_001f,
            true,
        );
        emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
        emit_const(&mut boot, 1, STAGE2_VA);
        boot.push(r_type(1, 0, 31, 0, 0x09)); // jalr $ra, $at (0x8000_0400)
        boot.push(NOP);
        boot.push(JR_RA);
        boot.push(NOP);

        let (rom, mut facts, boot_span) = build_synthetic_rom(&boot, &stage2_words);
        let admission = admit_boot_stage2_evaluated_overlays_v1(&rom, &mut facts, boot_span, None)
            .expect("KSEG0 + KUSEG companion admission succeeds");
        assert_eq!(admission.stages.len(), 2);
        assert_eq!(admission.stages[0].bank, "evaluated_boot_stage2_80000400");
        assert_eq!(admission.stages[0].physical_span(), Some(0x0000_0400..0x0000_0428));
        assert_eq!(admission.stages[1].bank, "evaluated_boot_stage2_tlb_00100400");
        assert_eq!(admission.stages[1].caller, "evaluated_boot_stage2_80000400");
        assert_eq!(admission.stages[1].start, 0x0010_0400);
        assert_eq!(admission.stages[1].physical_span(), Some(0x0000_0400..0x0000_0428));
        assert_eq!(admission.stages[0].input().bytes, admission.stages[1].input().bytes);
    }

    #[test]
    fn refuses_tainted_and_malformed_tlb_programming_in_boot_stage2() {
        const KUSEG_TARGET: u32 = 0x0010_0400;
        let stage2_words = vec![i_type(0x09, 2, 0, 1), JR_RA, NOP, NOP];

        // 1. Tainted EntryLo0 (from uninitialized $s0/$16)
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 4, 0);
            boot.push(mtc0(4, 0));
            boot.push(mtc0(16, 2)); // $s0 is uninitialized
            boot.push(TLBWI);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("tainted EntryLo0 must fail");
            assert!(err.contains("mtc0 source register uninitialized"), "err={err}");
        }

        // 2. Tainted EntryLo1 (from uninitialized $s1/$17)
        {
            let mut boot = Vec::new();
            boot.push(mtc0(17, 3));
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("tainted EntryLo1 must fail");
            assert!(err.contains("mtc0 source register uninitialized"), "err={err}");
        }

        // 3. Tainted EntryHi (from uninitialized $s2/$18, NOT saved from mfc0 EntryHi)
        {
            let mut boot = Vec::new();
            boot.push(mtc0(18, 10));
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("tainted EntryHi must fail");
            assert!(err.contains("mtc0 EntryHi source register uninitialized"), "err={err}");
        }

        // 4. Tainted PageMask (from uninitialized $s3/$19) and unsupported PageMask bits
        {
            let mut boot = Vec::new();
            boot.push(mtc0(19, 5));
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("tainted PageMask must fail");
            assert!(err.contains("mtc0 source register uninitialized"), "err={err}");
        }
        {
            let mut boot = Vec::new();
            emit_complete_kuseg_tlb_setup(&mut boot, 30, 0x0000_4000, 0, 1, 0x1f, false);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("unsupported PageMask must fail");
            assert!(err.contains("unsupported PageMask"), "err={err}");
        }

        // 5. Tainted Index (from uninitialized $s4/$20) and Index >= 32
        {
            let mut boot = Vec::new();
            boot.push(mtc0(20, 0));
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("tainted Index must fail");
            assert!(err.contains("mtc0 source register uninitialized"), "err={err}");
        }
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 4, 32);
            boot.push(mtc0(4, 0));
            boot.push(mtc0(0, 5));
            boot.push(mtc0(0, 10));
            boot.push(mtc0(0, 2));
            boot.push(mtc0(0, 3));
            boot.push(TLBWI);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("Index >= 32 must fail");
            assert!(err.contains("tlbwi Index out of bounds"), "err={err}");
        }

        // 6. tlbwr is always refused as nondeterministic
        {
            let mut boot = Vec::new();
            boot.push(TLBWR);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("tlbwr must fail");
            assert!(err.contains("nondeterministic Random"), "err={err}");
        }

        // 7. Incomplete TLB (only 31/32 slots written: 0..=29 + 31)
        {
            let mut boot = Vec::new();
            emit_complete_kuseg_tlb_setup(&mut boot, 29, 0x001f_e000, 0, 1, 0x1f, false);
            emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
            emit_const(&mut boot, 1, KUSEG_TARGET);
            boot.push(r_type(1, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("incomplete 31/32 TLB must fail");
            assert!(err.contains("boot TLB state incomplete"), "err={err}");
        }

        // 8. Overlapping duplicate TLB entries (slot 30 and slot 31 both map 0x0010_0400)
        {
            let mut boot = Vec::new();
            emit_complete_kuseg_tlb_setup(&mut boot, 30, 0x001f_e000, 0, 1, 0x1f, false);
            emit_const(&mut boot, 4, 30);
            boot.push(mtc0(4, 0));
            boot.push(TLBWI); // duplicate mapping into slot 30!
            boot.push(NOP);
            emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
            emit_const(&mut boot, 1, KUSEG_TARGET);
            boot.push(r_type(1, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("overlapping duplicate TLB entries must fail");
            assert!(err.contains("did not translate cleanly"), "err={err}");
        }

        // 9. Invalid V=0 page (EntryLo1 has V=0)
        {
            let mut boot = Vec::new();
            emit_complete_kuseg_tlb_setup(&mut boot, 30, 0x001f_e000, 0, 1, 0x1d, false); // bit 1 (V) clear
            emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
            emit_const(&mut boot, 1, KUSEG_TARGET);
            boot.push(r_type(1, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("V=0 TLB page must fail");
            assert!(err.contains("did not translate cleanly"), "err={err}");
        }

        // 10. Non-RDRAM physical page (PFN = 0x0080_0000 >> 12 = 0x800 -> EntryLo1 = (0x800 << 6) | 0x1f = 0x2_001f)
        {
            let mut boot = Vec::new();
            emit_complete_kuseg_tlb_setup(&mut boot, 30, 0x001f_e000, 0, 1, 0x0002_001f, false);
            emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
            emit_const(&mut boot, 1, KUSEG_TARGET);
            boot.push(r_type(1, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("non-RDRAM physical TLB target must fail");
            assert!(err.contains("did not translate cleanly"), "err={err}");
        }

        // 11. Non-Global (G=0) active slot with uninitialized transfer-time EntryHi
        {
            let mut boot = Vec::new();
            emit_complete_kuseg_tlb_setup(&mut boot, 30, 0x001f_e000, 0, 0, 0x1e, true); // G=0, cold EntryHi restored
            emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
            emit_const(&mut boot, 1, KUSEG_TARGET);
            boot.push(r_type(1, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("non-Global TLB with unknown transfer-time EntryHi must fail");
            assert!(err.contains("non-Global"), "err={err}");
        }
    }

    #[test]
    fn per_bit_gpr_and_fpu_taint_accepts_masked_lookahead_and_rejects_leaked_bits() {
        let stage2_words = vec![i_type(0x09, 2, 0, 9), JR_RA, NOP, NOP];

        // Clean case: uninit byte loaded into bits [23:16] of $t6 ($14) via lbu+sll+or,
        // while bits [15:0] are initialized; `and` with a 16-bit initialized mask
        // proves bits [63:0] of the result are 100% independent of the uninit byte.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0x8015_0000); // uninit RDRAM address
            emit_const(&mut boot, 14, 0x0000_1234); // low 16 bits valid
            boot.push(i_type(0x24, 8, 1, 0)); // lbu $at, 0($t0) -> uninit low 8 bits
            boot.push(r_type(0, 1, 1, 16, 0x00)); // sll $at, $at, 16 -> bits [23:16] uninit
            boot.push(r_type(14, 1, 14, 0, 0x25)); // or $t6, $t6, $at -> low 16 bits still valid
            emit_const(&mut boot, 9, 0x0000_00ff); // 16-bit mask with bits [63:8] = 0
            boot.push(r_type(9, 14, 10, 0, 0x24)); // and $t2, $t1, $t6 -> ALL 64 bits provably valid!
            boot.push(i_type(0x04, 10, 0, 1)); // beq $t2, $zero, +1 (must pass taint!)
            boot.push(NOP);
            emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
            emit_const(&mut boot, 1, STAGE2_VA);
            boot.push(r_type(1, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            run_two_contrast_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None)
                .expect("masked lookahead in upper bits must remain clean");
        }

        // Leak case: shifting the uninit upper bits DOWN into the masked low 16 bits
        // must fail closed on the branch!
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, 0x8015_0000);
            emit_const(&mut boot, 14, 0x0000_1234);
            boot.push(i_type(0x24, 8, 1, 0)); // lbu $at, 0($t0) -> uninit
            boot.push(r_type(0, 1, 1, 16, 0x00)); // sll $at, $at, 16
            boot.push(r_type(14, 1, 14, 0, 0x25)); // or $t6, $t6, $at
            boot.push(r_type(0, 14, 14, 16, 0x02)); // srl $t6, $t6, 16 -> uninit now in bits [7:0]!
            emit_const(&mut boot, 9, 0x0000_00ff);
            boot.push(r_type(9, 14, 10, 0, 0x24)); // and $t2, $t1, $t6 -> bits [7:0] STILL uninit!
            boot.push(i_type(0x04, 10, 0, 1)); // beq $t2, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("leaked uninit bits into branch must fail");
            assert!(err.contains("branch condition register uninitialized"), "err={err}");
        }

        // FPU taint: c.le.s on an uninitialized FGR followed by bc1tl must fail closed.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 4, 10);
            boot.push(0x4484_0000); // mtc1 $a0, $f0 (clean)
            boot.push(0x4680_0020); // cvt.s.w $f0, $f0 (clean)
            boot.push(0x4602_003e); // c.le.s $f0, $f2 ($f2 is uninitialized!)
            boot.push(0x4503_0001); // bc1tl +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("bc1tl on tainted FPU compare must fail");
            assert!(err.contains("fpu branch condition uninitialized"), "err={err}");
        }
    }

    #[test]
    fn refuses_b3_through_b8_taint_and_status_soundness_escapes() {
        const KUSEG_TARGET: u32 = 0x0010_0400;
        let stage2_words = vec![i_type(0x09, 2, 0, 7), JR_RA, NOP, NOP];

        // B3: Partial LWR (offset 0) preserves uninitialized upper 32 bits of rt.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 4, BOOT_VA); // $a0 = clean initialized address (offset 0)
            boot.push(r_type(9, 10, 8, 0, 0x26)); // xor $t0, $t1, $t2 (all 64 bits uninit)
            boot.push(r_type(0, 8, 8, 0, 0x3c)); // dsll32 $t0, $t0, 0 (upper 32 uninit, low 32 valid 0)
            boot.push(i_type(0x26, 4, 8, 0)); // lwr $t0, 0($a0) (partial 1-byte load: upper 32 MUST stay uninit!)
            boot.push(r_type(0, 8, 8, 0, 0x3e)); // dsrl32 $t0, $t0, 0 (moves uninit upper 32 down)
            boot.push(i_type(0x04, 8, 0, 1)); // beq $t0, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("partial LWR must preserve uninitialized upper 32 bits");
            assert!(err.contains("branch condition register uninitialized"), "err={err}");
        }

        // B4: Link delay slot sees updated `$ra = sign_ext(pc + 8)`, NOT stale `$ra = 0`.
        {
            let mut boot = Vec::new();
            boot.push(i_type(0x09, 0, 31, 0)); // addiu $ra, $zero, 0 (old $ra == 0)
            let jal_target = (BOOT_VA + 12) >> 2;
            boot.push((0x03 << 26) | (jal_target & 0x03ff_ffff)); // jal BOOT_VA + 12
            // Delay slot: `and $t0, $t0, $ra` where $t0 is uninit and new $ra = BOOT_VA + 12 != 0!
            boot.push(r_type(8, 31, 8, 0, 0x24)); // and $t0, $t0, $ra -> bits where (BOOT_VA+12) is 1 stay UNINIT!
            boot.push(i_type(0x04, 8, 0, 1)); // beq $t0, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("jal delay slot must evaluate `and` with updated $ra = pc + 8");
            assert!(err.contains("branch condition register uninitialized"), "err={err}");
        }

        // B5(a): FR=1 `mov.s` copies BOTH 32-bit halves, leaking uninit upper half into `dmfc1`.
        {
            let mut boot = Vec::new();
            boot.push(0x4480_0000); // mtc1 $zero, $f0 (sets only low 32 bits of fgr[0]; high 32 uninit!)
            boot.push(0x4600_0086); // mov.s $f2, $f0 (copies full 64-bit fgr[0] -> fgr[2])
            boot.push(0x4428_1000); // dmfc1 $t0, $f2 (reads full 64-bit fgr[2] with uninit high 32!)
            boot.push(i_type(0x04, 8, 0, 1)); // beq $t0, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("FR=1 mov.s must propagate uninitialized upper 32-bit half");
            assert!(err.contains("branch condition register uninitialized"), "err={err}");
        }

        // B5(b): FR=0 odd-register `mtc1 $zero, $f1` writes high half of `fgr[0]`, NOT
        // physical `fgr[1]`, so `add.s $f2, $f0, $f1` reads uninitialized `fgr[1]` low word!
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 4, 0x3000_0000); // CU0|CU1, FR=0
            boot.push(mtc0(4, 12)); // mtc0 $a0, Status
            boot.push(0x4480_0000); // mtc1 $zero, $f0 (fgr[0] low)
            boot.push(0x4480_0800); // mtc1 $zero, $f1 (fgr[0] high; fgr[1] stays uninit!)
            boot.push(0x4601_0080); // add.s $f2, $f0, $f1 (ft=$f1 reads physical fgr[1] low!)
            boot.push(0x4408_1000); // mfc1 $t0, $f2 -> MUST BE UNINIT!
            boot.push(i_type(0x04, 8, 0, 1)); // beq $t0, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("FR=0 odd ft in add.s must read uninitialized physical fgr[1]");
            assert!(err.contains("branch condition register uninitialized"), "err={err}");
        }

        // B6: `cfc1 $t0, $31` cannot launder tainted compare bit 23 or tainted arithmetic flags.
        {
            let mut boot = Vec::new();
            boot.push(0x44c0_f800); // ctc1 $zero, $31 (clean FCSR initially)
            boot.push(0x4480_0000); // mtc1 $zero, $f0 (clean)
            boot.push(0x4602_0032); // c.eq.s $f0, $f2 ($f2 is uninit -> taints fp_cond & fcsr!)
            boot.push(0x4448_f800); // cfc1 $t0, $31 -> MUST BE UNINIT!
            boot.push(r_type(0, 8, 8, 23, 0x02)); // srl $t0, $t0, 23
            boot.push(i_type(0x0c, 8, 8, 1)); // andi $t0, $t0, 1
            boot.push(i_type(0x04, 8, 0, 1)); // beq $t0, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("cfc1 $31 after tainted compare must remain uninitialized");
            assert!(err.contains("branch condition register uninitialized"), "err={err}");
        }
        {
            let mut boot = Vec::new();
            boot.push(0x44c0_f800); // ctc1 $zero, $31
            boot.push(0x4480_0000); // mtc1 $zero, $f0
            boot.push(0x4600_0032); // c.eq.s $f0, $f0 (clean fp_cond)
            boot.push(0x4602_0100); // add.s $f4, $f0, $f2 ($f2 uninit -> taints fcsr_flags!)
            boot.push(0x4448_f800); // cfc1 $t0, $31 -> MUST BE UNINIT!
            boot.push(i_type(0x04, 8, 0, 1)); // beq $t0, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("cfc1 $31 after tainted arithmetic must remain uninitialized");
            assert!(err.contains("branch condition register uninitialized"), "err={err}");
        }

        // B7: Restoring saved uninitialized EntryHi taints the CP0 write-latch so
        // `mfc0 $t1, $7` cannot launder uninitialized cold-reset EntryHi.
        {
            let mut boot = Vec::new();
            boot.push(mfc0(8, 10)); // mfc0 $t0, EntryHi (uninit, saved in entry_hi_saved_mask)
            boot.push(mtc0(8, 10)); // mtc0 $t0, EntryHi (permitted restore; taints write-latch!)
            boot.push(mfc0(9, 7)); // mfc0 $t1, $7 (reads cop0_write_latch -> MUST BE UNINIT!)
            boot.push(i_type(0x04, 9, 0, 1)); // beq $t1, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("mfc0 reg 7 after saved EntryHi restore must be uninitialized");
            assert!(err.contains("branch condition register uninitialized"), "err={err}");
        }

        // B8: Setting `CP0 Status.ERL = 1` makes KUSEG bypass TLB as direct physical,
        // so static TLB-mapped stage-2 translation must refuse the transfer.
        {
            let mut boot = Vec::new();
            emit_complete_kuseg_tlb_setup(
                &mut boot,
                30,
                0x001f_e000,
                0x0000_0000,
                0x0000_0001,
                0x0000_001f,
                false,
            );
            emit_pi_dma_stage2(&mut boot, 0x0000_0400, STAGE2_ROM_OFF, (stage2_words.len() * 4) as u32);
            emit_const(&mut boot, 4, BOOT_INITIAL_COP0_STATUS | (1 << 2)); // ERL = 1
            boot.push(mtc0(4, 12)); // mtc0 $a0, Status
            emit_const(&mut boot, 1, KUSEG_TARGET);
            boot.push(r_type(1, 0, 31, 0, 0x09)); // jalr $ra, $at (0x0010_0400)
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None, 0x55)
                .expect_err("KUSEG stage-2 transfer with Status.ERL=1 must fail");
            assert!(
                err.contains("unsupported transfer-time CP0 Status address mode"),
                "err={err}"
            );
        }
    }

    #[test]
    fn wave4a_ldl_ldr_byte_taint_covers_full_pair_and_rejects_partial_exposure() {
        let stage2_words = vec![i_type(0x09, 2, 0, 11), JR_RA, NOP, NOP];

        // Positive: unaligned `ldl $at, 0($t0); ldr $at, 7($t0)` from initialized
        // RDRAM fully initializes `$at` (previously uninitialized) and lets
        // `sdl`/`sdr` copy clean stage-2 bytes across contrasting fills.
        for misalign in [0i16, 1, 3, 5, 7] {
            let mut boot = Vec::new();
            emit_pi_dma_stage2(&mut boot, 0x0001_0000, STAGE2_ROM_OFF, 32);
            emit_const(&mut boot, 8, 0x8001_0000 + (misalign as u32)); // $t0 = initialized source
            emit_const(&mut boot, 9, STAGE2_VA); // $t1 = dest
            // Load 8 bytes via ldl/ldr into uninitialized $t2 ($10) and store via sdl/sdr.
            boot.push(i_type(0x1a, 8, 10, 0)); // ldl $t2, 0($t0)
            boot.push(i_type(0x1b, 8, 10, 7)); // ldr $t2, 7($t0)
            boot.push(i_type(0x2c, 9, 10, 0)); // sdl $t2, 0($t1)
            boot.push(i_type(0x2d, 9, 10, 7)); // sdr $t2, 7($t1)
            // Copy clean stage2_words into STAGE2_VA so entry block decodes cleanly.
            emit_pi_dma_stage2(
                &mut boot,
                0x0000_0400,
                STAGE2_ROM_OFF,
                (stage2_words.len() * 4) as u32,
            );
            emit_const(&mut boot, 1, STAGE2_VA);
            boot.push(r_type(1, 0, 31, 0, 0x09)); // jalr $ra, $at
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            run_two_contrast_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None)
                .unwrap_or_else(|err| {
                    panic!("ldl/ldr pair at misalign={misalign} must succeed: {err}")
                });
        }

        // Negative 1: partial `ldl` at misalign=3 without matching `ldr` leaves
        // low 3 bytes tainted, so branching on `$t2` must fail closed.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, BOOT_VA + 3); // initialized boot image, misalign=3
            boot.push(i_type(0x1a, 8, 10, 0)); // ldl $t2, 0($t0) -> only upper 5 bytes init!
            boot.push(i_type(0x04, 10, 0, 1)); // beq $t2, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(
                &rom,
                boot_span.va_start,
                boot_span.va_end,
                BOOT_VA,
                None,
                0x55,
            )
            .expect_err("partial ldl without ldr must stay tainted");
            assert!(
                err.contains("branch condition register uninitialized"),
                "err={err}"
            );
        }

        // Negative 2: `ldl` from initialized RAM + `ldr` from uninitialized RAM
        // must re-taint the low bytes and fail closed.
        {
            let mut boot = Vec::new();
            emit_const(&mut boot, 8, BOOT_VA); // aligned initialized -> all 8 bytes init after ldl
            emit_const(&mut boot, 9, 0x8015_0002); // uninitialized RDRAM
            boot.push(i_type(0x1a, 8, 10, 0)); // ldl $t2, 0($t0) -> full 8 bytes init
            boot.push(i_type(0x1b, 9, 10, 0)); // ldr $t2, 0($t1) -> low 3 bytes become UNINIT!
            boot.push(i_type(0x04, 10, 0, 1)); // beq $t2, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(
                &rom,
                boot_span.va_start,
                boot_span.va_end,
                BOOT_VA,
                None,
                0x55,
            )
            .expect_err("ldr from uninitialized memory must taint loaded low bytes");
            assert!(
                err.contains("branch condition register uninitialized"),
                "err={err}"
            );
        }
    }

    #[test]
    fn wave4a_tlbwi_invalid_slot_exempts_pagemask_while_valid_slot_enforces_it() {
        let stage2_words = vec![i_type(0x09, 2, 0, 13), JR_RA, NOP, NOP];
        const TLBR: u32 = 0x4200_0001;
        const TLBWI: u32 = 0x4200_0002;

        // Positive: `tlbr` on unwritten slot 0 taints `cop0_page_mask_init`, then
        // `tlbwi` writes an explicitly invalid entry (EntryLo0.V=0, EntryLo1.V=0)
        // without reinitializing `PageMask` -> must succeed.
        {
            let mut boot = Vec::new();
            boot.push(mtc0(0, 0)); // Index = 0
            boot.push(TLBR); // sets cop0_page_mask_init = false!
            emit_const(&mut boot, 8, 0x8000_0000);
            boot.push(mtc0(8, 10)); // EntryHi = 0x8000_0000
            boot.push(mtc0(0, 2)); // EntryLo0 = 0 (V=0)
            boot.push(mtc0(0, 3)); // EntryLo1 = 0 (V=0)
            boot.push(mtc0(0, 0)); // Index = 0
            boot.push(TLBWI); // invalid-slot tlbwi with uninit PageMask -> ALLOWED
            emit_pi_dma_stage2(
                &mut boot,
                0x0000_0400,
                STAGE2_ROM_OFF,
                (stage2_words.len() * 4) as u32,
            );
            emit_const(&mut boot, 1, STAGE2_VA);
            boot.push(r_type(1, 0, 31, 0, 0x09));
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            run_two_contrast_boot_stage2(&rom, boot_span.va_start, boot_span.va_end, BOOT_VA, None)
                .expect("V=0 invalid-slot tlbwi must not fail on uninitialized PageMask");
        }

        // Negative 1: `tlbwi` with V=1 (`EntryLo0.V == 1`) while `cop0_page_mask_init == false`
        // MUST still fail closed!
        {
            let mut boot = Vec::new();
            boot.push(mtc0(0, 0)); // Index = 0
            boot.push(TLBR); // cop0_page_mask_init = false
            emit_const(&mut boot, 8, 0x8000_0000);
            emit_const(&mut boot, 9, TLB_ENTRY_LO_VALID); // V=1!
            boot.push(mtc0(8, 10)); // EntryHi
            boot.push(mtc0(9, 2)); // EntryLo0 (V=1)
            boot.push(mtc0(0, 3)); // EntryLo1 (V=0)
            boot.push(mtc0(0, 0)); // Index = 0
            boot.push(TLBWI); // MUST FAIL!
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(
                &rom,
                boot_span.va_start,
                boot_span.va_end,
                BOOT_VA,
                None,
                0x55,
            )
            .expect_err("V=1 tlbwi with uninitialized PageMask must fail");
            assert!(
                err.contains("tlbwi with uninitialized CP0 TLB register"),
                "err={err}"
            );
        }

        // Negative 2: `tlbr` after a `V=0` `tlbwi` with uninitialized `PageMask`
        // must NOT launder `cop0_page_mask_init` back to true.
        {
            let mut boot = Vec::new();
            boot.push(mtc0(0, 0));
            boot.push(TLBR); // cop0_page_mask_init = false
            emit_const(&mut boot, 8, 0x8000_0000);
            boot.push(mtc0(8, 10));
            boot.push(mtc0(0, 2)); // V=0
            boot.push(mtc0(0, 3)); // V=0
            boot.push(mtc0(0, 0));
            boot.push(TLBWI); // records tlb_slot_page_mask_init[0] = false
            boot.push(TLBR); // reloads slot 0 -> cop0_page_mask_init MUST stay false!
            boot.push(mfc0(10, 5)); // mfc0 $t2, PageMask -> uninit!
            boot.push(i_type(0x04, 10, 0, 1)); // beq $t2, $zero, +1 -> MUST FAIL!
            boot.push(NOP);
            let (rom, _, boot_span) = build_synthetic_rom(&boot, &stage2_words);
            let err = run_single_boot_stage2(
                &rom,
                boot_span.va_start,
                boot_span.va_end,
                BOOT_VA,
                None,
                0x55,
            )
            .expect_err("tlbr after V=0 uninit-PageMask tlbwi must not launder PageMask");
            assert!(
                err.contains("branch condition register uninitialized"),
                "err={err}"
            );
        }
    }
}
