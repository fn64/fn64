//! Pure deterministic admission of self-materializing overlay `.bss` code.
//!
//! Some section-recipe overlays decrypt or generate a small helper routine into
//! their own zero-initialized `.bss` span `[bss_start, bss_end)` from their own
//! ROM-loaded `.text`/`.data` `[load_start, data_end)`, flush/invalidate caches
//! through verified resident `boot` cache-maintenance leaves, and invoke the
//! newly materialized `.bss` entry via a constant `jalr` or `jal`.
//!
//! This module proves the materialized `.bss` image with zero external state:
//! - Two independent isolated runs with contrasting uninitialized register and
//!   RDRAM fills (`0x00` vs `0x5a`) must reach the exact same `transfer_pc`
//!   with the exact same target VA, written byte mask, and `.bss` bytes.
//! - Read and write observers enforce that every guest read stays inside
//!   `[load_start, bss_end)` or the private scratch stack, and every guest
//!   write stays inside `[bss_start, bss_end)` or the private scratch stack
//!   (never mutating `.text`, `.data`, or external RDRAM).
//! - Any `jal` executed before `transfer_pc` must target a resident `boot`
//!   function re-verified against `rom` by [`is_cache_maintenance_leaf`], and
//!   its return clobbers caller-saved registers with the run's contrast fill.
//! - The materialized `.bss` slice is admitted as a live-SHA-256-guarded
//!   [`EvaluatedOverlayV1`] via [`MaterializationEvaluatorV1::OverlayBssSelfMaterializeV1`].

use super::EvaluatedOverlayV1;
use crate::{
    banks::{boot_tail::cfg_blocks_decode_cleanly, RecognizedIpl3},
    cfg::BlockTerminator,
    facts::{Fact, FactDb, MaterializationEvaluatorV1, MaterializedImageSourceV1, ProofState, RomAddressSpace},
    hardware_address::direct_mapped_physical_span,
    materialized_image::{evaluate_materialized_image_v1, MaterializedImageLimitsV1},
    overlay_recipe::OverlayLoadRecipeV1,
    pi_dma::epi_wrappers::is_cache_maintenance_leaf,
    resolve::{build_cfg_value_set_closed, IndirectProofState},
    NormalizedRom,
};
use fn64_cpu_runtime::{
    decode, set_read_observer, set_write_observer, BankId, BlockExit, DynamicMappedUnitCatalogV1,
    ExecutionKey, GuestPc, GuestReadEvent, GuestWriteEvent, Instruction, InstructionBudget, Rdram,
    ReadObserver, RecompContext, WriteObserver, WriterChannel, RDRAM_LEN,
};
use std::cell::RefCell;
use std::collections::BTreeSet;

const BOOT_ROM_START: usize = 0x1000;
const BOOT_ROM_MAX_BYTES: usize = 0x0010_0000;
const MAX_CACHE_LEAF_WORDS: usize = 64;
const MAX_CACHE_LEAVES: usize = 8;
const MAX_EVAL_STEPS: u64 = 16_384;
const MAX_BSS_EVAL_BYTES: u32 = 64 * 1024;
const PROBE_STACK_BYTES: u32 = 0x1000;
const RDRAM_KSEG0_START: u32 = 0x8000_0000;
const SENTINEL_RETURN_PC: u32 = 0x807f_fffc;

#[derive(Clone, Copy, Debug)]
pub(crate) struct OverlayBssSelfMaterializeParams<'a> {
    pub(crate) load_start: u32,
    pub(crate) data_end: u32,
    pub(crate) bss_start: u32,
    pub(crate) bss_end: u32,
    pub(crate) entry_pc: u32,
    pub(crate) transfer_pc: u32,
    pub(crate) output_va_start: u32,
    pub(crate) output_va_end: u32,
    pub(crate) cache_leaf_vas: &'a [u32],
}

struct BssProbeBounds {
    load_start: u32,
    bss_start: u32,
    bss_end: u32,
    stack_start: u32,
    stack_end: u32,
    active: bool,
    violation: bool,
    bss_written: Vec<u8>,
}

thread_local! {
    static BSS_PROBE_BOUNDS: RefCell<Option<BssProbeBounds>> = const { RefCell::new(None) };
}

fn bss_probe_observe_read(event: GuestReadEvent) {
    BSS_PROBE_BOUNDS.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(bounds) = borrow.as_mut() else {
            return;
        };
        if !bounds.active {
            return;
        }
        let Some(end) = event.physical_offset.checked_add(event.len) else {
            bounds.violation = true;
            return;
        };
        let in_overlay = event.physical_offset >= bounds.load_start && end <= bounds.bss_end;
        let in_stack = event.physical_offset >= bounds.stack_start && end <= bounds.stack_end;
        if !(in_overlay || in_stack) {
            bounds.violation = true;
        }
    });
}

fn bss_probe_observe_write(event: GuestWriteEvent) {
    BSS_PROBE_BOUNDS.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(bounds) = borrow.as_mut() else {
            return;
        };
        if !bounds.active {
            return;
        }
        let (off, width) = event.range();
        if event.channel() != WriterChannel::CpuInstructionStore {
            bounds.violation = true;
            return;
        }
        let Some(end) = off.checked_add(width) else {
            bounds.violation = true;
            return;
        };
        let in_bss = off >= bounds.bss_start && end <= bounds.bss_end;
        let in_stack = off >= bounds.stack_start && end <= bounds.stack_end;
        if !(in_bss || in_stack) {
            bounds.violation = true;
            return;
        }
        if in_bss {
            let start_off = (off - bounds.bss_start) as usize;
            let len = width as usize;
            for byte_idx in start_off..start_off + len {
                bounds.bss_written[byte_idx >> 3] |= 1u8 << (byte_idx & 7);
            }
        }
    });
}

struct SilentObserverGuard {
    prev_read: Option<ReadObserver>,
    prev_write: Option<WriteObserver>,
}

impl SilentObserverGuard {
    fn install() -> Self {
        Self {
            prev_read: set_read_observer(None),
            prev_write: set_write_observer(None),
        }
    }
}

impl Drop for SilentObserverGuard {
    fn drop(&mut self) {
        set_read_observer(self.prev_read);
        set_write_observer(self.prev_write);
    }
}

struct BssProbeObserverGuard {
    prev_read: Option<ReadObserver>,
    prev_write: Option<WriteObserver>,
}

impl BssProbeObserverGuard {
    fn install(bounds: BssProbeBounds) -> Option<Self> {
        let installed = BSS_PROBE_BOUNDS.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_some() {
                return false;
            }
            *slot = Some(bounds);
            true
        });
        if !installed {
            return None;
        }
        Some(Self {
            prev_read: set_read_observer(Some(bss_probe_observe_read)),
            prev_write: set_write_observer(Some(bss_probe_observe_write)),
        })
    }

    fn begin_execution(&self) {
        BSS_PROBE_BOUNDS.with(|cell| {
            if let Some(bounds) = cell.borrow_mut().as_mut() {
                bounds.active = true;
            }
        });
    }

    fn had_violation(&self) -> bool {
        BSS_PROBE_BOUNDS.with(|cell| cell.borrow().as_ref().is_none_or(|b| b.violation))
    }

    fn finish_execution(&self) -> (bool, Vec<u8>) {
        BSS_PROBE_BOUNDS.with(|cell| match cell.borrow_mut().as_mut() {
            Some(bounds) => {
                bounds.active = false;
                (bounds.violation, bounds.bss_written.clone())
            }
            None => (true, Vec::new()),
        })
    }
}

impl Drop for BssProbeObserverGuard {
    fn drop(&mut self) {
        set_read_observer(self.prev_read);
        set_write_observer(self.prev_write);
        BSS_PROBE_BOUNDS.with(|cell| *cell.borrow_mut() = None);
    }
}

fn byte_written(mask: &[u8], offset: usize) -> bool {
    mask.get(offset >> 3)
        .is_some_and(|&byte| (byte & (1u8 << (offset & 7))) != 0)
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let chunk = bytes.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
}

fn install_rdram_bytes(mem: &mut Rdram<'_>, start: u32, bytes: &[u8]) {
    for (offset, &byte) in bytes.iter().enumerate() {
        mem.store_b(
            0xffff_ffff_8000_0000 | u64::from(start + offset as u32),
            u32::from(byte),
        );
    }
}

fn install_rdram_zero(mem: &mut Rdram<'_>, start: u32, len: u32) {
    for offset in 0..len {
        mem.store_b(0xffff_ffff_8000_0000 | u64::from(start + offset), 0);
    }
}

fn read_rdram_bytes(mem: &Rdram<'_>, start: u32, len: u32) -> Vec<u8> {
    (0..len)
        .map(|offset| mem.load_bu(0xffff_ffff_8000_0000 | u64::from(start + offset)))
        .collect()
}

fn boot_entry_and_slice(rom: &NormalizedRom) -> Result<(u32, &[u8]), String> {
    let load_delta = RecognizedIpl3::from_build(fn64_runtime::Ipl3Build::identify(&rom.bytes))
        .map_or(0, RecognizedIpl3::load_delta);
    let boot_va_start = rom
        .header
        .entry_point
        .checked_sub(load_delta)
        .ok_or_else(|| "boot entry load_delta underflow".to_owned())?;
    let boot_rom_end = (BOOT_ROM_START + BOOT_ROM_MAX_BYTES).min(rom.bytes.len());
    let boot_bytes = rom
        .bytes
        .get(BOOT_ROM_START..boot_rom_end)
        .ok_or_else(|| "boot ROM slice unavailable".to_owned())?;
    Ok((boot_va_start, boot_bytes))
}

fn is_verified_boot_cache_leaf(boot_va_start: u32, boot_bytes: &[u8], va: u32) -> bool {
    if !va.is_multiple_of(4) {
        return false;
    }
    let Some(off) = va.checked_sub(boot_va_start) else {
        return false;
    };
    let off = off as usize;
    if off >= boot_bytes.len() {
        return false;
    }
    let avail = (boot_bytes.len() - off) / 4;
    let count = avail.min(MAX_CACHE_LEAF_WORDS);
    if count == 0 {
        return false;
    }
    let words: Vec<u32> = (0..count)
        .map(|i| read_u32_be(boot_bytes, off + i * 4).unwrap_or(0))
        .collect();
    is_cache_maintenance_leaf(&words)
}

fn verify_cache_leaf_vas(rom: &NormalizedRom, cache_leaf_vas: &[u32]) -> Result<(), String> {
    if cache_leaf_vas.len() > MAX_CACHE_LEAVES {
        return Err(format!(
            "cache_leaf_vas count {} exceeds limit {MAX_CACHE_LEAVES}",
            cache_leaf_vas.len()
        ));
    }
    if !cache_leaf_vas.windows(2).all(|w| w[0] < w[1]) {
        return Err("cache_leaf_vas must be strictly sorted and unique".to_owned());
    }
    if cache_leaf_vas.is_empty() {
        return Ok(());
    }
    let (boot_va_start, boot_bytes) = boot_entry_and_slice(rom)?;
    for &va in cache_leaf_vas {
        if !is_verified_boot_cache_leaf(boot_va_start, boot_bytes, va) {
            return Err(format!(
                "cache leaf 0x{va:08x} is not a verified boot cache-maintenance leaf"
            ));
        }
    }
    Ok(())
}

fn choose_disjoint_stack_pa(load_phys: u32, bss_end_phys: u32) -> Result<(u32, u32), String> {
    let sentinel_page = (SENTINEL_RETURN_PC & 0x1fff_ffff) & !0x0fff;
    let occ_start = load_phys & !0x0fff;
    let occ_end = bss_end_phys
        .checked_add(0x0fff)
        .map(|v| v & !0x0fff)
        .ok_or_else(|| "overlay physical end overflow".to_owned())?;
    let candidates = [0x0000_2000u32, occ_end, sentinel_page.saturating_sub(PROBE_STACK_BYTES)];
    for start in candidates {
        let Some(end) = start.checked_add(PROBE_STACK_BYTES) else {
            continue;
        };
        if start >= 0x0000_1000 && end <= sentinel_page && (end <= occ_start || start >= occ_end) {
            return Ok((start, end));
        }
    }
    Err("no disjoint scratch stack region in RDRAM".to_owned())
}

fn verify_transfer_delay_slot(
    delay_word: u32,
    context: &RecompContext,
    load_phys: u32,
    bss_end_phys: u32,
) -> Result<(), String> {
    let decoded = decode(delay_word);
    if decoded.is_prohibited_in_delay_slot()
        || matches!(
            decoded,
            Instruction::Unknown { .. }
                | Instruction::ReservedCop0 { .. }
                | Instruction::ReservedCop1 { .. }
        )
    {
        return Err("prohibited or invalid instruction in transfer delay slot".to_owned());
    }
    let store_spec: Option<(u8, i16, u32, bool)> = match decoded {
        Instruction::Sb { base, off, .. } => Some((base, off, 1, false)),
        Instruction::Sh { base, off, .. } => Some((base, off, 2, false)),
        Instruction::Sw { base, off, .. } | Instruction::Swc1 { base, off, .. } => {
            Some((base, off, 4, false))
        }
        Instruction::Sd { base, off, .. } | Instruction::Sdc1 { base, off, .. } => {
            Some((base, off, 8, false))
        }
        Instruction::Swl { base, off, .. } | Instruction::Swr { base, off, .. } => {
            Some((base, off, 4, true))
        }
        Instruction::Sdl { base, off, .. } | Instruction::Sdr { base, off, .. } => {
            Some((base, off, 8, true))
        }
        Instruction::Sc { .. } | Instruction::Scd { .. } => {
            return Err("atomic store-conditional unsupported in transfer delay slot".to_owned());
        }
        _ => None,
    };
    if let Some((base, offset, width, align_down)) = store_spec {
        let ea = (context.r(base) as u32).wrapping_add(i32::from(offset) as u32);
        let start = if align_down { ea & !(width - 1) } else { ea };
        let Some(end) = start.checked_add(width) else {
            return Err("delay-slot store address overflow".to_owned());
        };
        let Some(span) = direct_mapped_physical_span(start, end) else {
            return Err(format!(
                "delay-slot store to non-direct-mapped address 0x{start:08x}"
            ));
        };
        if span.start < bss_end_phys && load_phys < span.end {
            return Err(format!(
                "delay-slot store [0x{:08x}, 0x{:08x}) overlaps overlay [0x{load_phys:08x}, 0x{bss_end_phys:08x})",
                span.start, span.end
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SingleRunOutcome {
    target_pc: u32,
    bss_bytes: Vec<u8>,
    bss_written: Vec<u8>,
}

fn run_single_bss_materialize(
    source_bytes: &[u8],
    load_start: u32,
    data_end: u32,
    bss_start: u32,
    bss_end: u32,
    entry_pc: u32,
    transfer_pc: u32,
    cache_leaf_vas: &[u32],
    fill_byte: u8,
) -> Result<SingleRunOutcome, String> {
    let overlay_phys = direct_mapped_physical_span(load_start, bss_end)
        .ok_or_else(|| "overlay span is not direct-mapped KSEG0/KSEG1".to_owned())?;
    let data_phys = direct_mapped_physical_span(load_start, data_end)
        .ok_or_else(|| "overlay loaded span is not direct-mapped".to_owned())?;
    let bss_phys = direct_mapped_physical_span(bss_start, bss_end)
        .ok_or_else(|| "overlay BSS span is not direct-mapped".to_owned())?;
    if (overlay_phys.end as usize) > RDRAM_LEN {
        return Err("overlay physical span exceeds RDRAM".to_owned());
    }
    let bss_len = bss_end - bss_start;
    if bss_len == 0 || bss_len > MAX_BSS_EVAL_BYTES {
        return Err(format!("overlay BSS length 0x{bss_len:x} out of bounds"));
    }
    let (stack_start_pa, stack_end_pa) = choose_disjoint_stack_pa(overlay_phys.start, overlay_phys.end)?;

    // Uniform fill bytes are invariant under Rdram's XOR-3 byte swizzle.
    let mut rdram_backing = vec![fill_byte; RDRAM_LEN];
    let fill_word = u32::from_ne_bytes([fill_byte; 4]);
    let bounds = BssProbeBounds {
        load_start: overlay_phys.start,
        bss_start: bss_phys.start,
        bss_end: bss_phys.end,
        stack_start: stack_start_pa,
        stack_end: stack_end_pa,
        active: false,
        violation: false,
        bss_written: vec![0u8; (bss_len as usize).div_ceil(8)],
    };
    let guard = BssProbeObserverGuard::install(bounds)
        .ok_or_else(|| "BSS probe observer already active".to_owned())?;

    {
        let _silent = SilentObserverGuard::install();
        let mut setup_mem = Rdram::new(&mut rdram_backing);
        install_rdram_bytes(&mut setup_mem, data_phys.start, source_bytes);
        install_rdram_zero(&mut setup_mem, bss_phys.start, bss_len);
    }

    let mut context = RecompContext::new();
    for reg in 1u8..=30 {
        if reg != 29 {
            context.set_r32(reg, fill_word as i32);
        }
    }
    let initial_sp = (RDRAM_KSEG0_START | (stack_end_pa - 0x40)) as i32;
    context.set_r32(29, initial_sp);
    context.set_r32(31, SENTINEL_RETURN_PC as i32);
    context.set_thread_return_pc(Some(SENTINEL_RETURN_PC));

    let mut catalog = DynamicMappedUnitCatalogV1::new_linked();
    guard.begin_execution();
    let exec_result: Result<u32, String> = {
        let mut mem = Rdram::new(&mut rdram_backing);
        let mut pc = entry_pc;
        let mut total_insns = 0u64;

        loop {
            if guard.had_violation() {
                break Err(format!("read/write bounds violation before 0x{pc:08x}"));
            }
            if pc == transfer_pc {
                let off = (transfer_pc - load_start) as usize;
                let transfer_word = read_u32_be(source_bytes, off)
                    .ok_or_else(|| "transfer_pc outside source".to_owned())?;
                let delay_word = read_u32_be(source_bytes, off + 4)
                    .ok_or_else(|| "transfer delay slot outside source".to_owned())?;
                let target_pc = match decode(transfer_word) {
                    Instruction::Jalr { rs, rd: 31 } => context.r(rs) as u32,
                    Instruction::Jal { target } => {
                        (transfer_pc.wrapping_add(4) & 0xf000_0000) | (target << 2)
                    }
                    other => {
                        break Err(format!(
                            "transfer_pc 0x{transfer_pc:08x} is {other:?}, expected jalr/jal"
                        ));
                    }
                };
                if let Err(err) = verify_transfer_delay_slot(
                    delay_word,
                    &context,
                    overlay_phys.start,
                    overlay_phys.end,
                ) {
                    break Err(err);
                }
                break Ok(target_pc);
            }
            if cache_leaf_vas.binary_search(&pc).is_ok() {
                for reg in (1u8..=15).chain(24u8..=25) {
                    context.set_r32(reg, fill_word as i32);
                }
                pc = context.r(31) as u32;
                if !pc.is_multiple_of(4) || pc < load_start || pc >= data_end {
                    break Err(format!("cache leaf return pc 0x{pc:08x} outside overlay"));
                }
                continue;
            }
            if !pc.is_multiple_of(4) || pc < load_start || pc >= data_end {
                break Err(format!("pc 0x{pc:08x} outside overlay loaded image"));
            }
            let rel = (pc - load_start) as usize;
            let Some(word) = read_u32_be(source_bytes, rel) else {
                break Err(format!("pc 0x{pc:08x} unreadable"));
            };
            if decode(word).has_delay_slot()
                && pc.checked_add(4).is_none_or(|delay| delay >= data_end)
            {
                break Err(format!("delay slot at 0x{pc:08x} outside overlay"));
            }
            let budget = InstructionBudget::new(2).expect("nonzero budget");
            let run = match catalog.activate_and_run(
                ExecutionKey::new(BankId::new(0), GuestPc::new(pc)),
                budget,
                &mut context,
                &mut mem,
                |_| false,
            ) {
                Ok(run) => run,
                Err(error) => break Err(format!("guest fault at 0x{pc:08x}: {error:?}")),
            };
            if run.instructions.iter().any(|inst| {
                let pa = inst.physical_address;
                pa < data_phys.start || pa.checked_add(4).is_none_or(|end| end > data_phys.end)
            }) {
                break Err(format!("fetched instruction outside overlay at 0x{pc:08x}"));
            }
            total_insns = total_insns.saturating_add(u64::from(run.run.instructions));
            if total_insns > MAX_EVAL_STEPS {
                break Err(format!("exceeded {MAX_EVAL_STEPS}-instruction limit"));
            }
            if guard.had_violation() {
                break Err(format!("read/write bounds violation at 0x{pc:08x}"));
            }
            match run.run.exit {
                BlockExit::Transfer(next)
                | BlockExit::Checkpoint(next)
                | BlockExit::Yield(next) => {
                    if run.run.instructions == 0 {
                        break Err(format!("zero progress at 0x{pc:08x}"));
                    }
                    pc = next.pc.get();
                }
                BlockExit::ResolveTransfer { target_pc, .. }
                | BlockExit::ResolveCall { target_pc, .. } => {
                    if run.run.instructions == 0 {
                        break Err(format!("zero progress at 0x{pc:08x}"));
                    }
                    pc = target_pc.get();
                }
                other => break Err(format!("unexpected exit at 0x{pc:08x}: {other:?}")),
            }
        }
    };
    let (violation, bss_written) = guard.finish_execution();
    let target_pc = exec_result?;
    if violation {
        return Err("read/write bounds violation".to_owned());
    }
    let bss_bytes = {
        let _silent = SilentObserverGuard::install();
        let read_mem = Rdram::new(&mut rdram_backing);
        read_rdram_bytes(&read_mem, bss_phys.start, bss_len)
    };
    Ok(SingleRunOutcome {
        target_pc,
        bss_bytes,
        bss_written,
    })
}

fn run_two_contrast_bss_materialize_isolated(
    source_bytes: &[u8],
    load_start: u32,
    data_end: u32,
    bss_start: u32,
    bss_end: u32,
    entry_pc: u32,
    transfer_pc: u32,
    cache_leaf_vas: &[u32],
) -> Result<SingleRunOutcome, String> {
    std::thread::scope(|scope| {
        match scope
            .spawn(|| {
                let run_zero = run_single_bss_materialize(
                    source_bytes,
                    load_start,
                    data_end,
                    bss_start,
                    bss_end,
                    entry_pc,
                    transfer_pc,
                    cache_leaf_vas,
                    0x00,
                )?;
                let run_alt = run_single_bss_materialize(
                    source_bytes,
                    load_start,
                    data_end,
                    bss_start,
                    bss_end,
                    entry_pc,
                    transfer_pc,
                    cache_leaf_vas,
                    0x5a,
                )?;
                if run_zero != run_alt {
                    return Err(
                        "BSS self-materialization depended on uninitialized register or memory state"
                            .to_owned(),
                    );
                }
                Ok(run_zero)
            })
            .join()
        {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// Pure, content-addressed re-derivation of `OverlayBssSelfMaterializeV1`.
pub(crate) fn evaluate_overlay_bss_self_materialize_v1(
    rom: &NormalizedRom,
    source_bytes: &[u8],
    params: OverlayBssSelfMaterializeParams<'_>,
) -> Result<Vec<u8>, String> {
    if ![
        params.load_start,
        params.data_end,
        params.bss_start,
        params.bss_end,
        params.entry_pc,
        params.transfer_pc,
        params.output_va_start,
        params.output_va_end,
    ]
    .into_iter()
    .all(|v| v.is_multiple_of(4))
    {
        return Err("unaligned overlay BSS self-materialization address".to_owned());
    }
    if !(params.load_start < params.data_end
        && params.data_end <= params.bss_start
        && params.bss_start < params.bss_end)
    {
        return Err("invalid overlay BSS section ordering".to_owned());
    }
    if usize::try_from(params.data_end - params.load_start).ok() != Some(source_bytes.len()) {
        return Err("source byte length does not match [load_start, data_end)".to_owned());
    }
    if !(params.load_start <= params.entry_pc && params.entry_pc < params.data_end)
        || !(params.load_start <= params.transfer_pc
            && params.transfer_pc.checked_add(8).is_some_and(|e| e <= params.data_end))
    {
        return Err("entry_pc or transfer_pc outside [load_start, data_end)".to_owned());
    }
    if !(params.bss_start <= params.output_va_start
        && params.output_va_start < params.output_va_end
        && params.output_va_end <= params.bss_end)
    {
        return Err("output VA span outside [bss_start, bss_end)".to_owned());
    }

    verify_cache_leaf_vas(rom, params.cache_leaf_vas)?;

    let outcome = run_two_contrast_bss_materialize_isolated(
        source_bytes,
        params.load_start,
        params.data_end,
        params.bss_start,
        params.bss_end,
        params.entry_pc,
        params.transfer_pc,
        params.cache_leaf_vas,
    )?;

    if outcome.target_pc != params.output_va_start {
        return Err(format!(
            "transfer target 0x{:08x} disagrees with output_va_start 0x{:08x}",
            outcome.target_pc, params.output_va_start
        ));
    }

    let out_start = (params.output_va_start - params.bss_start) as usize;
    let out_end = (params.output_va_end - params.bss_start) as usize;
    for offset in out_start..out_end {
        if !byte_written(&outcome.bss_written, offset) {
            return Err(format!(
                "output byte at 0x{:08x} was not written by overlay materializer",
                params.bss_start + offset as u32
            ));
        }
    }

    let output_bytes = outcome.bss_bytes[out_start..out_end].to_vec();
    let closure = build_cfg_value_set_closed(
        "overlay_bss_self_materialize_verify",
        &output_bytes,
        params.output_va_start,
        &[params.output_va_start],
    );
    if !cfg_blocks_decode_cleanly(&closure.cfg, &output_bytes, params.output_va_start) {
        return Err("materialized BSS code failed clean CFG decode".to_owned());
    }
    if !output_bytes.chunks_exact(4).any(|w| w != [0, 0, 0, 0]) {
        return Err("materialized BSS code is all zeros".to_owned());
    }
    Ok(output_bytes)
}

/// Discover and admit self-materialized `.bss` executable code for any
/// section-recipe overlay whose `.text` deterministically writes and calls
/// code inside its own `.bss`.
pub fn admit_overlay_bss_self_materialized_overlays_v1(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    overlays: &[(&str, &OverlayLoadRecipeV1)],
) -> Result<Vec<EvaluatedOverlayV1>, String> {
    let Ok((boot_va_start, boot_bytes)) = boot_entry_and_slice(rom) else {
        return Ok(Vec::new());
    };
    let mut admitted = Vec::new();
    let mut seen_banks = BTreeSet::new();

    for &(bank_name, recipe) in overlays {
        if recipe.bss_end <= recipe.bss_start
            || recipe.bss_end - recipe.bss_start > MAX_BSS_EVAL_BYTES
            || recipe.load_start != recipe.text_start
            || recipe.text_end > recipe.data_end
            || recipe.data_end > recipe.bss_start
        {
            continue;
        }
        let Some(overlay_bytes) = rom
            .bytes
            .get(recipe.rom_start as usize..recipe.rom_end as usize)
        else {
            continue;
        };
        let text_len = (recipe.text_end - recipe.text_start) as usize;
        let Some(text_bytes) = overlay_bytes.get(..text_len) else {
            continue;
        };

        let closure = build_cfg_value_set_closed(
            bank_name,
            text_bytes,
            recipe.text_start,
            &[recipe.text_start],
        );

        let mut candidate_transfers: Vec<(u32, u32)> = Vec::new();
        let mut cache_leaves = BTreeSet::new();
        for block in &closure.cfg.blocks {
            match &block.terminator {
                BlockTerminator::Call { target, .. } => {
                    if *target >= recipe.bss_start
                        && *target < recipe.bss_end
                        && target.is_multiple_of(4)
                    {
                        if let Some(site_pc) = block.end_va.checked_sub(8) {
                            candidate_transfers.push((site_pc, *target));
                        }
                    } else if is_verified_boot_cache_leaf(boot_va_start, boot_bytes, *target) {
                        cache_leaves.insert(*target);
                    }
                }
                BlockTerminator::ResolvedIndirect {
                    targets,
                    via_call: true,
                } => {
                    if let [target] = targets.as_slice() {
                        if *target >= recipe.bss_start
                            && *target < recipe.bss_end
                            && target.is_multiple_of(4)
                        {
                            if let Some(site_pc) = block.end_va.checked_sub(8) {
                                let exhaustive = closure.indirect.iter().any(|r| {
                                    r.site_pc == site_pc
                                        && r.via_call
                                        && r.state == IndirectProofState::Exhaustive
                                        && r.targets.as_slice() == [*target]
                                });
                                if exhaustive {
                                    candidate_transfers.push((site_pc, *target));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if candidate_transfers.is_empty() || cache_leaves.len() > MAX_CACHE_LEAVES {
            continue;
        }
        let cache_leaf_vas: Vec<u32> = cache_leaves.into_iter().collect();

        for (transfer_pc, target_va) in candidate_transfers {
            let Ok(outcome) = run_two_contrast_bss_materialize_isolated(
                overlay_bytes,
                recipe.load_start,
                recipe.data_end,
                recipe.bss_start,
                recipe.bss_end,
                recipe.text_start,
                transfer_pc,
                &cache_leaf_vas,
            ) else {
                continue;
            };
            if outcome.target_pc != target_va {
                continue;
            }
            let start_off = (target_va - recipe.bss_start) as usize;
            let mut written_end_off = start_off;
            while written_end_off < outcome.bss_bytes.len()
                && byte_written(&outcome.bss_written, written_end_off)
            {
                written_end_off += 1;
            }
            written_end_off &= !3;
            if written_end_off <= start_off {
                continue;
            }
            let written_slice = &outcome.bss_bytes[start_off..written_end_off];
            let target_closure = build_cfg_value_set_closed(
                "overlay_bss_self_materialize_probe",
                written_slice,
                target_va,
                &[target_va],
            );
            if !cfg_blocks_decode_cleanly(&target_closure.cfg, written_slice, target_va) {
                continue;
            }
            let Some(output_va_end) = target_closure
                .cfg
                .blocks
                .iter()
                .map(|b| b.end_va)
                .max()
                .filter(|&end| end > target_va && end.is_multiple_of(4))
            else {
                continue;
            };
            if (output_va_end - target_va) as usize > written_slice.len() {
                continue;
            }

            let stage_bank = format!("evaluated_bss_{bank_name}_{target_va:08x}");
            if !seen_banks.insert(stage_bank.clone()) {
                continue;
            }
            let source = MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: recipe.rom_start,
                rom_end: recipe.rom_end,
                cursor: 0,
            };
            let evaluator = MaterializationEvaluatorV1::OverlayBssSelfMaterializeV1 {
                load_start: recipe.load_start,
                data_end: recipe.data_end,
                bss_start: recipe.bss_start,
                bss_end: recipe.bss_end,
                entry_pc: recipe.text_start,
                transfer_pc,
                output_va_start: target_va,
                output_va_end,
                cache_leaf_vas: cache_leaf_vas.clone(),
            };
            let out_len = (output_va_end - target_va) as usize;
            let image = evaluate_materialized_image_v1(
                rom,
                facts,
                &source,
                &evaluator,
                MaterializedImageLimitsV1 {
                    max_streams: 1,
                    max_stream_output_bytes: out_len,
                    max_aggregate_output_bytes: out_len,
                    ..Default::default()
                },
            )
            .map_err(|error| format!("evaluating {stage_bank}: {error}"))?;
            let fact = facts.insert(Fact::EvaluatedImage {
                bank: stage_bank.clone(),
                va_start: target_va,
                va_end: output_va_end,
                receipt: image.receipt().clone(),
            });
            facts
                .conclude(
                    format!("bank:{stage_bank}"),
                    ProofState::Proven,
                    vec![fact],
                    "overlay_bss_self_materialize_v1",
                )
                .map_err(|error| error.to_string())?;
            admitted.push(EvaluatedOverlayV1 {
                bank: stage_bank,
                caller: bank_name.to_owned(),
                caller_digest: recipe.text_sha256.clone(),
                start: target_va,
                text_end: output_va_end,
                bss_end: output_va_end,
                image,
            });
        }
    }

    Ok(admitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        banks::BOOT_BANK,
        catalog_transfer_fixed_point::{
            compose_catalog_bound_direct_transfer_fixed_point_v1, CatalogTransferFixedPointLimitsV1,
        },
        closure::scoreboard,
        dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput},
        facts::{BankAddr, FunctionEntryEvidence},
        generation_topology::build_generation_topology_with_evaluated_overlays_v1,
        materialized_image::{rederive_materialized_image_v1, MaterializedImageLimitsV1},
        overlay_recipe::OVERLAY_RECIPE_SCHEMA_V1,
        rom::normalize,
        runtime_generation_catalog::build_backed_dense_generation_catalog_v1,
        snapshot::MaterializedBankInput,
    };
    use sha2::{Digest, Sha256};

    const BOOT_VA: u32 = 0x8000_0400;
    const BOOT_LEN: u32 = 0x1000;
    const BOOT_HELPER_VA: u32 = 0x8000_0440;
    const CACHE_LEAF_VA: u32 = 0x8000_0480;
    const NON_CACHE_LEAF_VA: u32 = 0x8000_04c0;
    const OV_ROM_START: u32 = 0x4000;
    const OV_LOAD_VA: u32 = 0x8030_0000;
    const OV_TEXT_END: u32 = 0x8030_0080;
    const OV_DATA_END: u32 = 0x8030_00a0;
    const OV_BSS_START: u32 = 0x8030_00a0;
    const OV_BSS_TARGET: u32 = 0x8030_00b0;
    const OV_BSS_END: u32 = 0x8030_0100;
    const XOR_KEY: u32 = 0x1234_5678;

    fn put_u32(buf: &mut [u8], off: usize, word: u32) {
        buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
    }

    fn jal(target: u32) -> u32 {
        (0x03u32 << 26) | ((target & 0x0fff_ffff) >> 2)
    }

    fn lui(rt: u32, imm: u16) -> u32 {
        (0x0fu32 << 26) | (rt << 16) | u32::from(imm)
    }

    fn ori(rs: u32, rt: u32, imm: u16) -> u32 {
        (0x0du32 << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
    }

    fn addiu(rs: u32, rt: u32, imm: i16) -> u32 {
        (0x09u32 << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
    }

    fn lw(base: u32, rt: u32, off: i16) -> u32 {
        (0x23u32 << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
    }

    fn sw(base: u32, rt: u32, off: i16) -> u32 {
        (0x2bu32 << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
    }

    fn xor_r(rs: u32, rt: u32, rd: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | 0x26
    }

    fn bne(rs: u32, rt: u32, offset_words: i16) -> u32 {
        (0x05u32 << 26) | (rs << 21) | (rt << 16) | u32::from(offset_words as u16)
    }

    fn jalr(rs: u32) -> u32 {
        (rs << 21) | (31 << 11) | 0x09
    }

    fn build_synthetic_rom(delay_slot_word: u32, call_va: u32, extra_insn: u32) -> (NormalizedRom, OverlayLoadRecipeV1) {
        let mut raw = vec![0u8; 0x8000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_VA);

        // Resident boot entry: calls overlay at OV_LOAD_VA and returns.
        let boot_entry = [
            addiu(29, 29, -24),
            sw(29, 31, 20),
            jal(OV_LOAD_VA),
            0,
            lw(29, 31, 20),
            0x03e0_0008, // jr $ra
            addiu(29, 29, 24),
        ];
        for (i, &w) in boot_entry.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }

        // Resident boot helper called by the decrypted BSS function.
        let helper_off = 0x1000 + (BOOT_HELPER_VA - BOOT_VA) as usize;
        put_u32(&mut raw, helper_off, addiu(0, 2, 1));
        put_u32(&mut raw, helper_off + 4, 0x03e0_0008);
        put_u32(&mut raw, helper_off + 8, 0);

        // Verified pure cache-maintenance leaf at CACHE_LEAF_VA.
        let cache_off = 0x1000 + (CACHE_LEAF_VA - BOOT_VA) as usize;
        put_u32(&mut raw, cache_off, 0xbd10_0000); // cache 16, 0($t0)
        put_u32(&mut raw, cache_off + 4, 0x03e0_0008); // jr $ra
        put_u32(&mut raw, cache_off + 8, 0);

        // Non-cache leaf (writes memory) at NON_CACHE_LEAF_VA for negative control.
        let non_cache_off = 0x1000 + (NON_CACHE_LEAF_VA - BOOT_VA) as usize;
        put_u32(&mut raw, non_cache_off, sw(29, 2, 0));
        put_u32(&mut raw, non_cache_off + 4, 0x03e0_0008);
        put_u32(&mut raw, non_cache_off + 8, 0);

        // Decrypted payload to live at OV_BSS_TARGET: calls BOOT_HELPER_VA and returns.
        let decrypted_words = [
            addiu(29, 29, -24),
            sw(29, 31, 20),
            jal(BOOT_HELPER_VA),
            0,
            lw(29, 31, 20),
            0x03e0_0008,
            addiu(29, 29, 24),
            0,
        ];

        // Overlay .text: XOR-decrypts 8 words from [0x8030_0080, 0x8030_00a0) into
        // [0x8030_00b0, 0x8030_00d0), runs optional `extra_insn`, calls `call_va`,
        // then invokes `jalr $t9` ($t9 = OV_BSS_TARGET) with `delay_slot_word`.
        let ov_text = [
            addiu(29, 29, -24),                                   // +0x00
            sw(29, 31, 20),                                       // +0x04
            lui(3, 0x8030),                                       // +0x08: $v1 = src
            addiu(3, 3, 0x0080),                                  // +0x0c
            lui(4, 0x8030),                                       // +0x10: $a0 = dst
            addiu(4, 4, 0x00b0),                                  // +0x14
            lui(5, 0x8030),                                       // +0x18: $a1 = end
            addiu(5, 5, 0x00a0),                                  // +0x1c
            lui(2, (XOR_KEY >> 16) as u16),                       // +0x20: $v0 = key
            ori(2, 2, XOR_KEY as u16),                            // +0x24
            // Loop (+0x28):
            lw(3, 8, 0),                                          // +0x28: lw $t0, 0($v1)
            addiu(3, 3, 4),                                       // +0x2c
            xor_r(8, 2, 8),                                       // +0x30
            sw(4, 8, 0),                                          // +0x34
            bne(3, 5, -5),                                        // +0x38 -> +0x28
            addiu(4, 4, 4),                                       // +0x3c
            extra_insn,                                           // +0x40
            jal(call_va),                                         // +0x44
            0,                                                    // +0x48
            lui(25, 0x8030),                                      // +0x4c: $t9 = OV_BSS_TARGET
            addiu(25, 25, 0x00b0),                                // +0x50
            lui(1, 0x800d),                                       // +0x54: $at = 0x800d_0000
            jalr(25),                                             // +0x58: transfer_pc
            delay_slot_word,                                      // +0x5c
            lw(29, 31, 20),                                       // +0x60
            0x03e0_0008,                                          // +0x64: jr $ra
            addiu(29, 29, 24),                                    // +0x68
        ];
        for (i, &w) in ov_text.iter().enumerate() {
            put_u32(&mut raw, OV_ROM_START as usize + i * 4, w);
        }
        // Encrypted .data at OV_ROM_START + 0x80.
        for (i, &w) in decrypted_words.iter().enumerate() {
            put_u32(&mut raw, OV_ROM_START as usize + 0x80 + i * 4, w ^ XOR_KEY);
        }

        let rom = normalize(&raw).unwrap();
        let ov_rom_end = OV_ROM_START + (OV_DATA_END - OV_LOAD_VA);
        let loaded = &rom.bytes[OV_ROM_START as usize..ov_rom_end as usize];
        let text = &loaded[..(OV_TEXT_END - OV_LOAD_VA) as usize];
        let recipe = OverlayLoadRecipeV1 {
            schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
            descriptor_rom_offset: 0x2000,
            rom_start: OV_ROM_START,
            rom_end: ov_rom_end,
            load_start: OV_LOAD_VA,
            text_start: OV_LOAD_VA,
            text_end: OV_TEXT_END,
            data_start: OV_TEXT_END,
            data_end: OV_DATA_END,
            bss_start: OV_BSS_START,
            bss_end: OV_BSS_END,
            loaded_sha256: format!("{:x}", Sha256::digest(loaded)),
            text_sha256: format!("{:x}", Sha256::digest(text)),
        };
        (rom, recipe)
    }

    #[test]
    fn self_materializing_overlay_bss_admits_rederives_and_closes_composition() {
        // Delay slot stores to 0x800d_0000 (disjoint from [0x8030_0000, 0x8030_0100)).
        let (rom, recipe) = build_synthetic_rom(sw(1, 0, 0), CACHE_LEAF_VA, 0);
        let mut facts = FactDb::new();
        let boot_fact = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x1000 + BOOT_LEN,
            va_start: BOOT_VA,
            va_end: BOOT_VA + BOOT_LEN,
        });
        facts
            .conclude("bank:boot", ProofState::Proven, vec![boot_fact], "test")
            .unwrap();
        let boot_entry_addr = BankAddr::new(BOOT_BANK, BOOT_VA);
        let entry_fact = facts.insert(Fact::FunctionEntryClaim {
            target: boot_entry_addr.clone(),
            detector: crate::facts::CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                crate::facts::function_entry_subject(&boot_entry_addr),
                ProofState::Proven,
                vec![boot_fact, entry_fact],
                "test",
            )
            .unwrap();
        let ov_fact = facts.insert(Fact::RomMapping {
            bank: "ov0".to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: recipe.rom_start,
            rom_end: recipe.rom_end,
            va_start: recipe.load_start,
            va_end: recipe.data_end,
        });
        facts
            .conclude("bank:ov0", ProofState::Proven, vec![ov_fact], "test")
            .unwrap();

        let stages = admit_overlay_bss_self_materialized_overlays_v1(
            &rom,
            &mut facts,
            &[("ov0", &recipe)],
        )
        .unwrap();
        assert_eq!(stages.len(), 1);
        let stage = &stages[0];
        assert_eq!(stage.start, OV_BSS_TARGET);
        assert_eq!(stage.text_end, OV_BSS_TARGET + 28);
        assert_eq!(stage.caller, "ov0");
        assert_eq!(stage.caller_digest, recipe.text_sha256);

        // Receipt must re-derive identically with an empty FactDb.
        let rederived = rederive_materialized_image_v1(
            &rom,
            &FactDb::new(),
            stage.image.receipt(),
            MaterializedImageLimitsV1::default(),
        )
        .unwrap();
        assert_eq!(rederived, stage.image);

        // Full guarded topology + backed catalog + transfer fixed-point closes with u=0.
        let dense_inputs = [
            DenseAotGenerationInput {
                name: BOOT_BANK,
                source_rom_start: 0x1000,
                source_rom_end: 0x1000 + BOOT_LEN,
                load_start: BOOT_VA,
                text_start: BOOT_VA,
                text_end: BOOT_VA + BOOT_LEN,
                data_start: BOOT_VA + BOOT_LEN,
                data_end: BOOT_VA + BOOT_LEN,
                bss_start: BOOT_VA + BOOT_LEN,
                bss_end: BOOT_VA + BOOT_LEN,
            },
            DenseAotGenerationInput::from(("ov0", &recipe)),
        ];
        let dense_pack = build_dense_aot_pack_v1(&rom, &dense_inputs).unwrap();
        let topology = build_generation_topology_with_evaluated_overlays_v1(
            &rom,
            &dense_pack,
            BOOT_BANK,
            b"test:bss-self-mat:v1:",
            std::slice::from_ref(&recipe),
            &[],
            &stages,
        )
        .unwrap();
        let catalog = build_backed_dense_generation_catalog_v1(&rom, &dense_pack, &topology).unwrap();
        let boot_bytes = &rom.bytes[0x1000..(0x1000 + BOOT_LEN) as usize];
        let ov_bytes = &rom.bytes[recipe.rom_start as usize..recipe.rom_end as usize];
        let inputs = [
            MaterializedBankInput {
                bank: BOOT_BANK,
                va_start: BOOT_VA,
                bytes: boot_bytes,
                seed_roots: &[BOOT_VA],
            },
            MaterializedBankInput {
                bank: "ov0",
                va_start: recipe.load_start,
                bytes: ov_bytes,
                seed_roots: &[],
            },
            stage.input(),
        ];
        let fixed = compose_catalog_bound_direct_transfer_fixed_point_v1(
            &rom,
            &facts,
            &inputs,
            &dense_pack,
            &topology,
            &catalog,
            CatalogTransferFixedPointLimitsV1::default(),
        )
        .unwrap();
        let board = scoreboard(fixed.validated().snapshots());
        assert_eq!(board.unsupported, 0);
        assert!(board.total_destinations >= 3);
    }

    #[test]
    fn self_materializing_overlay_bss_negative_controls_fail_closed() {
        // 1. Non-cache-maintenance boot call is refused.
        let (rom_bad_call, recipe_bad_call) =
            build_synthetic_rom(0, NON_CACHE_LEAF_VA, 0);
        let mut facts = FactDb::new();
        assert!(
            admit_overlay_bss_self_materialized_overlays_v1(
                &rom_bad_call,
                &mut facts,
                &[("ov0", &recipe_bad_call)],
            )
            .unwrap()
            .is_empty()
        );

        // 2. Delay-slot store overlapping overlay BSS (`sw $zero, 0($t9)`) is refused.
        let (rom_bad_delay, recipe_bad_delay) =
            build_synthetic_rom(sw(25, 0, 0), CACHE_LEAF_VA, 0);
        assert!(
            admit_overlay_bss_self_materialized_overlays_v1(
                &rom_bad_delay,
                &mut facts,
                &[("ov0", &recipe_bad_delay)],
            )
            .unwrap()
            .is_empty()
        );

        // 3. Dependence on uninitialized register (`sw $s0, 0($t9)`? Use `sw $s0, -4($a0)` into BSS)
        //    is caught by the two-run contrast fill (0x00 vs 0x5a).
        let (rom_uninit, recipe_uninit) =
            build_synthetic_rom(0, CACHE_LEAF_VA, sw(4, 16, -4));
        assert!(
            admit_overlay_bss_self_materialized_overlays_v1(
                &rom_uninit,
                &mut facts,
                &[("ov0", &recipe_uninit)],
            )
            .unwrap()
            .is_empty()
        );

        // 4. Write outside BSS (mutating overlay .text via `sw $zero, -0xb0($a0)` -> 0x8030_0020)
        //    is refused by the write observer.
        let (rom_text_write, recipe_text_write) =
            build_synthetic_rom(0, CACHE_LEAF_VA, sw(4, 0, -0xb0));
        assert!(
            admit_overlay_bss_self_materialized_overlays_v1(
                &rom_text_write,
                &mut facts,
                &[("ov0", &recipe_text_write)],
            )
            .unwrap()
            .is_empty()
        );

        // 5. Read outside overlay `[load_start, bss_end)` (`lw $t0, 0($zero)` -> 0x0000_0000?
        //    Use `lw $t0, -0x1000($v1)` reading 0x802f_f0a0) is refused by the read observer.
        let (rom_ext_read, recipe_ext_read) =
            build_synthetic_rom(0, CACHE_LEAF_VA, lw(3, 8, -0x1000));
        assert!(
            admit_overlay_bss_self_materialized_overlays_v1(
                &rom_ext_read,
                &mut facts,
                &[("ov0", &recipe_ext_read)],
            )
            .unwrap()
            .is_empty()
        );
    }
}
