//! Mechanical recovery of non-overlapping physical code banks loaded directly
//! from the proven IPL3 `boot` bank via `osPiStartDma` or a CFG-verified
//! 1-level `osPiStartDma(..., OS_READ, ...)` wrapper.
//!
//! Every admitted bank must clear all seven soundness gates:
//! 1. `bank:boot` is `Proven` in `db` with a physical `RomMapping`.
//! 2. `discover_pi_start_dma_host_binding` uniquely recognizes `osPiStartDma`
//!    in `boot`.
//! 3. Each DMA call site and its delay slot are `WordClass::ProvenCode` in
//!    `boot`'s authoritative CFG (seeded from `rom.header.entry_point` plus
//!    proven `osCreateThread` / semantic-callback entries).
//! 4. Transfer direction is `PiDmaDirection::ToRdram` (`OS_READ = 0`) and the
//!    device address normalizes into a 4-byte-aligned cartridge ROM interval
//!    inside `rom.bytes` (rejecting IPL3 `< 0x1000`, SRAM/FlashRAM
//!    `0x0500_0000..0x1000_0000`, and PIF `>= 0x1fc0_0000`).
//! 5. Destination RDRAM span `[va_start, va_end)` is a valid direct-mapped
//!    physical span within the 8 MiB N64 RDRAM window (`<= 0x0080_0000`),
//!    strictly disjoint in physical RDRAM from `boot` and from every other
//!    distinct constant `ToRdram` DMA candidate (overlapping shared-slot
//!    overlays remain withheld for catalog-bound generation topology).
//! 6. Executable corroboration: at least one authoritative transfer (direct
//!    call/jump or exhaustive resolved indirect call) from `boot` or an
//!    already-admitted `BootPiDma` bank lands at a 4-byte-aligned VA inside
//!    `[va_start, va_end)`.
//! 7. Clean decode: `resolve::build_cfg_value_set_closed` from the incoming
//!    authoritative targets produces at least one proven basic block with no
//!    `InvalidInstruction`, `MissingDelaySlot`, `RanOffEnd`, or prohibited
//!    control transfer in a delay slot.

use super::BOOT_BANK;
use crate::cfg::{BlockTerminator, Cfg, WordClass};
use crate::facts::{BankAddr, Fact, FactDb, ProofState, RomAddressSpace};
use crate::hardware_address::direct_mapped_physical_span;
use crate::host_bindings::discover_pi_start_dma_host_binding;
use crate::loaders::VirtualAddress;
use crate::pi_dma::{
    infer_pi_start_dma_wrappers, normalize_cart_rom_device_address, slice_load_request_calls,
    slice_os_pi_start_dma_calls, PiDmaDirection,
};
use crate::resolve::build_cfg_value_set_closed;
use crate::rom::NormalizedRom;
use crate::snapshot::derive_boot_authority_roots;
use fn64_cpu_runtime::decoder::decode;
use std::collections::{BTreeMap, BTreeSet};

const RDRAM_WINDOW_BYTES: u32 = 0x0080_0000;
const MAX_BOOT_PI_DMA_BANKS: usize = 64;
const MAX_CORROBORATION_ROUNDS: usize = 8;

/// Summary returned by [`scan_boot_pi_dma_banks`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootPiDmaReport {
    pub wrappers_verified: usize,
    pub candidate_loads: usize,
    pub overlapping_candidates_withheld: usize,
    pub admitted_banks: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CandidateSource {
    DirectPiStartDma {
        call_pc: u32,
        os_pi_start_dma: u32,
    },
    VerifiedWrapper {
        call_pc: u32,
        wrapper_va: u32,
        os_pi_start_dma: u32,
        chunked: bool,
        size_is_end: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CandidateKey {
    va_start: u32,
    va_end: u32,
    rom_start: u32,
    rom_end: u32,
}

#[derive(Debug, Clone)]
struct CandidateLoad {
    key: CandidateKey,
    phys_start: u32,
    phys_end: u32,
    sources: Vec<CandidateSource>,
}

fn spans_overlap(a_start: u32, a_end: u32, b_start: u32, b_end: u32) -> bool {
    a_start < b_end && b_start < a_end
}

fn proven_boot_mapping(db: &FactDb) -> Option<(u32, u32, u32, u32)> {
    db.proven_rom_mappings().into_iter().find_map(|fact| {
        let Fact::RomMapping {
            bank,
            rom_space: RomAddressSpace::Physical,
            rom_start,
            rom_end,
            va_start,
            va_end,
        } = fact
        else {
            return None;
        };
        (bank == BOOT_BANK).then_some((*rom_start, *rom_end, *va_start, *va_end))
    })
}

fn is_proven_call_site(cfg: &Cfg, call_pc: u32) -> bool {
    let Some(delay_pc) = call_pc.checked_add(4) else {
        return false;
    };
    cfg.word_class.get(&call_pc) == Some(&WordClass::ProvenCode)
        && cfg.word_class.get(&delay_pc) == Some(&WordClass::ProvenCode)
}

fn collect_authoritative_outgoing_targets(
    cfg: &Cfg,
    bank_va_start: u32,
    bank_va_end: u32,
    out: &mut BTreeSet<u32>,
) {
    let mut record = |target: u32| {
        if target.is_multiple_of(4) && !(bank_va_start <= target && target < bank_va_end) {
            out.insert(target);
        }
    };
    for block in &cfg.blocks {
        match &block.terminator {
            BlockTerminator::Call { target, .. }
            | BlockTerminator::Tail { target }
            | BlockTerminator::UnconditionalBranch { target }
            | BlockTerminator::Branch { target, .. }
            | BlockTerminator::BranchLikely { target, .. } => record(*target),
            BlockTerminator::ResolvedIndirect {
                targets,
                via_call: true,
            } => {
                for &target in targets {
                    record(target);
                }
            }
            _ => {}
        }
    }
}

fn bank_cfg_decodes_cleanly(cfg: &Cfg, bank_bytes: &[u8], va_start: u32) -> bool {
    if cfg.blocks.is_empty() {
        return false;
    }
    for block in &cfg.blocks {
        match block.terminator {
            BlockTerminator::InvalidInstruction { .. }
            | BlockTerminator::MissingDelaySlot { .. }
            | BlockTerminator::RanOffEnd
            | BlockTerminator::SelfReferentialBranch { .. } => return false,
            BlockTerminator::Call { .. }
            | BlockTerminator::Tail { .. }
            | BlockTerminator::UnconditionalBranch { .. }
            | BlockTerminator::Branch { .. }
            | BlockTerminator::BranchLikely { .. }
            | BlockTerminator::Return
            | BlockTerminator::Indirect { .. }
            | BlockTerminator::ResolvedIndirect { .. } => {
                let Some(delay_pc) = block.end_va.checked_sub(4) else {
                    return false;
                };
                let Some(offset) = delay_pc.checked_sub(va_start) else {
                    return false;
                };
                let Some(word_bytes) = bank_bytes.get(offset as usize..offset as usize + 4) else {
                    return false;
                };
                let delay_word =
                    u32::from_be_bytes(word_bytes.try_into().expect("four-byte delay word"));
                if decode(delay_word).is_prohibited_in_delay_slot() {
                    return false;
                }
            }
            BlockTerminator::Fallthrough { .. }
            | BlockTerminator::Trap
            | BlockTerminator::DataFence { .. } => {}
        }
    }
    true
}

/// Recover non-overlapping, executable-corroborated physical code banks loaded
/// from `boot` via constant `osPiStartDma` or verified 1-level wrapper calls.
pub fn scan_boot_pi_dma_banks(rom: &NormalizedRom, db: &mut FactDb) -> BootPiDmaReport {
    let mut report = BootPiDmaReport::default();
    let Some((boot_rom_start, boot_rom_end, boot_va_start, boot_va_end)) = proven_boot_mapping(db)
    else {
        return report;
    };
    let Some(boot_phys) = direct_mapped_physical_span(boot_va_start, boot_va_end) else {
        return report;
    };
    let Some(boot_bytes) = rom
        .bytes
        .get(boot_rom_start as usize..boot_rom_end as usize)
    else {
        return report;
    };
    if !boot_bytes.len().is_multiple_of(4) {
        return report;
    }
    let entry_point = rom.header.entry_point;
    if !entry_point.is_multiple_of(4)
        || !(boot_va_start <= entry_point && entry_point < boot_va_end)
    {
        return report;
    }

    let boot_words: Vec<u32> = boot_bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_be_bytes(chunk.try_into().expect("four-byte word")))
        .collect();

    let Ok(Some(pi_binding)) = discover_pi_start_dma_host_binding(&boot_words, boot_va_start)
    else {
        return report;
    };
    let os_pi_start_dma = pi_binding.vram;
    if !(boot_va_start <= os_pi_start_dma && os_pi_start_dma < boot_va_end) {
        return report;
    }

    let Some(boot_roots) =
        derive_boot_authority_roots(boot_bytes, boot_va_start, boot_va_end, entry_point)
    else {
        return report;
    };
    let boot_closure = build_cfg_value_set_closed(BOOT_BANK, boot_bytes, boot_va_start, &boot_roots);

    let rom_len = match u32::try_from(rom.bytes.len()) {
        Ok(len) => len,
        Err(_) => return report,
    };

    let mut candidates = BTreeMap::<CandidateKey, CandidateLoad>::new();
    let mut record_candidate =
        |dev_addr: u32, byte_len: u32, va_start: u32, source: CandidateSource| {
            let Some((rom_start, rom_end)) =
                normalize_cart_rom_device_address(dev_addr, byte_len, rom_len)
            else {
                return;
            };
            if !va_start.is_multiple_of(4) {
                return;
            }
            let Some(va_end) = va_start.checked_add(byte_len) else {
                return;
            };
            let Some(phys) = direct_mapped_physical_span(va_start, va_end) else {
                return;
            };
            if phys.end > RDRAM_WINDOW_BYTES {
                return;
            }
            if spans_overlap(phys.start, phys.end, boot_phys.start, boot_phys.end) {
                return;
            }
            let key = CandidateKey {
                va_start,
                va_end,
                rom_start,
                rom_end,
            };
            candidates
                .entry(key)
                .or_insert_with(|| CandidateLoad {
                    key,
                    phys_start: phys.start,
                    phys_end: phys.end,
                    sources: Vec::new(),
                })
                .sources
                .push(source);
        };

    if let Ok(direct_slices) = slice_os_pi_start_dma_calls(
        &boot_words,
        VirtualAddress::new(boot_va_start),
        VirtualAddress::new(os_pi_start_dma),
        RDRAM_WINDOW_BYTES,
    ) {
        for slice in direct_slices {
            let call_pc = slice.call_pc.get();
            if !is_proven_call_site(&boot_closure.cfg, call_pc) {
                continue;
            }
            let (Some(candidate), Some(dram_ptr)) = (slice.candidate(), slice.dram_pointer.proven())
            else {
                continue;
            };
            if candidate.direction != PiDmaDirection::ToRdram {
                continue;
            }
            record_candidate(
                candidate.device_address.get(),
                candidate.byte_count.get(),
                dram_ptr.get(),
                CandidateSource::DirectPiStartDma {
                    call_pc,
                    os_pi_start_dma,
                },
            );
        }
    }

    let wrappers = infer_pi_start_dma_wrappers(
        &boot_words,
        boot_va_start,
        VirtualAddress::new(os_pi_start_dma),
    );
    report.wrappers_verified = wrappers.len();
    for wrapper in wrappers {
        if boot_closure.cfg.word_class.get(&wrapper.entry_va) != Some(&WordClass::ProvenCode) {
            continue;
        }
        let Ok(slices) = slice_load_request_calls(
            &boot_words,
            VirtualAddress::new(boot_va_start),
            VirtualAddress::new(wrapper.entry_va),
            RDRAM_WINDOW_BYTES,
            wrapper.dram_register,
            wrapper.device_register,
            wrapper.size_register,
        ) else {
            continue;
        };
        for slice in slices {
            let call_pc = slice.call_pc.get();
            if !is_proven_call_site(&boot_closure.cfg, call_pc) {
                continue;
            }
            let (Some(candidate), Some(dram_ptr)) = (slice.candidate(), slice.dram_pointer.proven())
            else {
                continue;
            };
            let raw_dev = candidate.device_address.get();
            let raw_size = candidate.byte_count.get();
            let Some(byte_len) = (if wrapper.size_is_end {
                raw_size.checked_sub(raw_dev)
            } else {
                Some(raw_size)
            }) else {
                continue;
            };
            record_candidate(
                raw_dev,
                byte_len,
                dram_ptr.get(),
                CandidateSource::VerifiedWrapper {
                    call_pc,
                    wrapper_va: wrapper.entry_va,
                    os_pi_start_dma,
                    chunked: wrapper.chunked,
                    size_is_end: wrapper.size_is_end,
                },
            );
        }
    }

    let all_candidates: Vec<CandidateLoad> = candidates.into_values().collect();
    report.candidate_loads = all_candidates.len();
    if all_candidates.is_empty() {
        return report;
    }

    // Withhold any candidate whose physical RDRAM span overlaps another
    // distinct constant `ToRdram` load (shared-slot overlays require
    // generation-catalog topology rather than flat multi-bank composition).
    let mut non_overlapping = Vec::new();
    for (idx, candidate) in all_candidates.iter().enumerate() {
        let overlaps_other = all_candidates.iter().enumerate().any(|(other_idx, other)| {
            other_idx != idx
                && spans_overlap(
                    candidate.phys_start,
                    candidate.phys_end,
                    other.phys_start,
                    other.phys_end,
                )
        });
        if overlaps_other {
            report.overlapping_candidates_withheld += 1;
        } else {
            non_overlapping.push(candidate.clone());
        }
    }
    if non_overlapping.is_empty() {
        return report;
    }

    // Bounded fixed-point executable corroboration starting from `boot`'s
    // authoritative outgoing transfers.
    let mut outgoing_targets = BTreeSet::new();
    collect_authoritative_outgoing_targets(
        &boot_closure.cfg,
        boot_va_start,
        boot_va_end,
        &mut outgoing_targets,
    );

    let mut admitted_indices = BTreeSet::new();
    let mut admitted_seed_roots: BTreeMap<usize, Vec<u32>> = BTreeMap::new();

    for _round in 0..MAX_CORROBORATION_ROUNDS {
        let mut added_any = false;
        for (idx, candidate) in non_overlapping.iter().enumerate() {
            if admitted_indices.contains(&idx) {
                continue;
            }
            if admitted_indices.len() >= MAX_BOOT_PI_DMA_BANKS {
                break;
            }
            let seeds: Vec<u32> = outgoing_targets
                .range(candidate.key.va_start..candidate.key.va_end)
                .copied()
                .collect();
            if seeds.is_empty() {
                continue;
            }
            let Some(bank_bytes) = rom
                .bytes
                .get(candidate.key.rom_start as usize..candidate.key.rom_end as usize)
            else {
                continue;
            };
            let probe_name = format!("boot_pidma_probe_{idx}");
            let closure =
                build_cfg_value_set_closed(&probe_name, bank_bytes, candidate.key.va_start, &seeds);
            if !bank_cfg_decodes_cleanly(&closure.cfg, bank_bytes, candidate.key.va_start) {
                continue;
            }
            collect_authoritative_outgoing_targets(
                &closure.cfg,
                candidate.key.va_start,
                candidate.key.va_end,
                &mut outgoing_targets,
            );
            admitted_indices.insert(idx);
            admitted_seed_roots.insert(idx, seeds);
            added_any = true;
        }
        if !added_any {
            break;
        }
    }

    for (bank_ordinal, idx) in admitted_indices.into_iter().enumerate() {
        let candidate = &non_overlapping[idx];
        let bank_name = format!("boot_pidma_{bank_ordinal}");
        let seeds = &admitted_seed_roots[&idx];
        let source_summary = match &candidate.sources[0] {
            CandidateSource::DirectPiStartDma {
                call_pc,
                os_pi_start_dma,
            } => format!(
                "direct osPiStartDma (0x{os_pi_start_dma:08x}) at boot 0x{call_pc:08x}"
            ),
            CandidateSource::VerifiedWrapper {
                call_pc,
                wrapper_va,
                os_pi_start_dma,
                chunked,
                size_is_end,
            } => format!(
                "CFG-verified {} wrapper 0x{wrapper_va:08x} (size_is_end={size_is_end}, osPiStartDma=0x{os_pi_start_dma:08x}) at boot 0x{call_pc:08x}",
                if *chunked { "chunked" } else { "1-shot" },
            ),
        };
        let evidence_fact = db.insert(Fact::Evidence {
            subject: BankAddr::new(&bank_name, candidate.key.va_start),
            note: format!(
                "{source_summary}: ROM [0x{:x},0x{:x}) -> VA [0x{:08x},0x{:08x}) corroborated by {} authoritative target(s) (first 0x{:08x})",
                candidate.key.rom_start,
                candidate.key.rom_end,
                candidate.key.va_start,
                candidate.key.va_end,
                seeds.len(),
                seeds[0],
            ),
        });
        let mapping_fact = db.insert(Fact::RomMapping {
            bank: bank_name.clone(),
            rom_space: RomAddressSpace::Physical,
            rom_start: candidate.key.rom_start,
            rom_end: candidate.key.rom_end,
            va_start: candidate.key.va_start,
            va_end: candidate.key.va_end,
        });
        db.conclude(
            format!("bank:{bank_name}"),
            ProofState::Proven,
            vec![evidence_fact, mapping_fact],
            "boot_pi_dma_corroborated_physical_bank",
        )
        .expect("first conclusion for boot_pidma bank");
        report.admitted_banks += 1;
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rom::normalize;

    const BOOT_VA: u32 = 0x8000_0400;
    const BOOT_ROM_START: usize = 0x1000;
    const BOOT_LEN: usize = 0x4000;
    const NOP: u32 = 0;
    const JR_RA: u32 = 0x03e0_0008;

    fn i_type(op: u32, rs: u32, rt: u32, imm: i16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
    }

    fn u_type(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u32)
    }

    fn r_type(rs: u32, rt: u32, rd: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | funct
    }

    fn jal(target: u32) -> u32 {
        (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
    }

    /// Clean-room recognized `osPiStartDma` body matching `host_bindings::io`.
    fn pi_start_dma_body(callee_va: u32) -> Vec<u32> {
        let mut words = vec![
            i_type(0x09, 29, 29, -48), // addiu $sp, $sp, -48
            i_type(0x0f, 0, 9, -32000), // lui $t1, 0x8300
            i_type(0x23, 9, 9, 16),     // lw $t1, 16($t1)
            i_type(0x2b, 29, 31, 44),   // sw $ra, 44($sp)
            i_type(0x05, 9, 0, 3),      // bne $t1, $zero, +3
            NOP,
            NOP, // patched below to unconditional branch
            i_type(0x09, 0, 2, -1), // addiu $v0, $zero, -1
            i_type(0x05, 6, 0, 2),  // bne $a2, $zero, +2
            i_type(0x09, 0, 8, 12), // addiu $t0, $zero, 12
            i_type(0x09, 0, 8, 11), // addiu $t0, $zero, 11
            i_type(0x29, 4, 8, 0),  // sh $t0, 0($a0)
            i_type(0x28, 4, 5, 2),  // sb $a1, 2($a0)
            i_type(0x28, 4, 0, 3),  // sb $zero, 3($a0)
            i_type(0x23, 29, 8, 72), // lw $t0, 72($sp)
            i_type(0x2b, 4, 8, 4),   // sw $t0, 4($a0)
            i_type(0x23, 29, 8, 64), // lw $t0, 64($sp)
            i_type(0x2b, 4, 8, 8),   // sw $t0, 8($a0)
            i_type(0x2b, 4, 7, 12),  // sw $a3, 12($a0)
            i_type(0x23, 29, 8, 68), // lw $t0, 68($sp)
            i_type(0x2b, 4, 8, 16),  // sw $t0, 16($a0)
            jal(callee_va),
            NOP,
            i_type(0x23, 29, 31, 44), // lw $ra, 44($sp)
            JR_RA,
            i_type(0x09, 29, 29, 48), // addiu $sp, $sp, 48
        ];
        words[6] = i_type(0x04, 0, 0, (words.len() - 10) as i16);
        words
    }

    fn emit_const32(out: &mut Vec<u32>, reg: u32, val: u32) {
        out.push(u_type(0x0f, 0, reg, (val >> 16) as u16));
        out.push(u_type(0x0d, reg, reg, (val & 0xffff) as u16));
    }

    fn write_words(buf: &mut [u8], rom_off: usize, words: &[u32]) {
        for (i, &w) in words.iter().enumerate() {
            buf[rom_off + i * 4..rom_off + (i + 1) * 4].copy_from_slice(&w.to_be_bytes());
        }
    }

    fn build_rom_with_proven_boot(
        boot_words: &[u32],
        segments: &[(usize, &[u32])],
    ) -> (NormalizedRom, FactDb) {
        let mut buf = vec![0u8; 0x20_0000];
        buf[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        buf[8..12].copy_from_slice(&BOOT_VA.to_be_bytes());
        buf[0x20..0x24].copy_from_slice(b"BDMA");
        buf[0x3b..0x3f].copy_from_slice(b"NBDE");
        write_words(&mut buf, BOOT_ROM_START, boot_words);
        for &(off, words) in segments {
            write_words(&mut buf, off, words);
        }
        let rom = normalize(&buf).expect("valid synthetic z64");
        let mut db = FactDb::new();
        let mapping = db.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_string(),
            rom_space: RomAddressSpace::Physical,
            rom_start: BOOT_ROM_START as u32,
            rom_end: (BOOT_ROM_START + BOOT_LEN) as u32,
            va_start: BOOT_VA,
            va_end: BOOT_VA + BOOT_LEN as u32,
        });
        db.conclude(
            "bank:boot",
            ProofState::Proven,
            vec![mapping],
            "test_proven_boot",
        )
        .expect("conclude boot");
        (rom, db)
    }

    #[test]
    fn admits_direct_kseg1_pidma_bank_corroborated_by_boot_call() {
        let pi_off_words = 0x200usize;
        let pi_va = BOOT_VA + (pi_off_words as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        // Direct osPiStartDma(&mb, 0, OS_READ=0, 0xb010_0000, 0x8020_0000, 0x1000, &mq)
        entry.push(i_type(0x09, 29, 29, -0x30));
        emit_const32(&mut entry, 6, 0); // direction = OS_READ
        emit_const32(&mut entry, 7, 0xb010_0000); // KSEG1 PI_DOM1_ADDR2 -> rom 0x10_0000
        emit_const32(&mut entry, 8, 0x8020_0000); // dramAddr
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000); // byte_count
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);
        // Authoritative call into the DMA'd bank!
        entry.push(jal(0x8020_0000));
        entry.push(NOP);
        entry.push(JR_RA);
        entry.push(i_type(0x09, 29, 29, 0x30));

        boot[..entry.len()].copy_from_slice(&entry);
        let pi_body = pi_start_dma_body(pi_callee_va);
        boot[pi_off_words..pi_off_words + pi_body.len()].copy_from_slice(&pi_body);
        boot[pi_off_words + 0x40] = JR_RA;

        // Clean MIPS target function at ROM 0x10_0000
        let target_fn = [JR_RA, NOP];
        let (rom, mut db) = build_rom_with_proven_boot(&boot, &[(0x10_0000, &target_fn)]);

        let report = scan_boot_pi_dma_banks(&rom, &mut db);
        assert_eq!(report.candidate_loads, 1);
        assert_eq!(report.overlapping_candidates_withheld, 0);
        assert_eq!(report.admitted_banks, 1);
        let mappings = db.proven_rom_mappings();
        assert_eq!(mappings.len(), 2);
        assert!(mappings.iter().any(|f| matches!(
            f,
            Fact::RomMapping {
                bank,
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x10_0000,
                rom_end: 0x10_1000,
                va_start: 0x8020_0000,
                va_end: 0x8020_1000,
            } if bank == "boot_pidma_0"
        )));
    }

    #[test]
    fn admits_verified_wrapper_and_enforces_all_soundness_rejections() {
        let wrapper_off = 0x180usize;
        let wrapper_va = BOOT_VA + (wrapper_off as u32) * 4;
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        entry.push(i_type(0x09, 29, 29, -0x30));

        // 1. Valid verified wrapper load (ROM 0x10_0000 -> VA 0x8020_0000, corroborated)
        emit_const32(&mut entry, 4, 0x0010_0000);
        emit_const32(&mut entry, 5, 0x8020_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 2. Data-only load (ROM 0x10_2000 -> VA 0x8022_0000, never targeted -> rejected)
        emit_const32(&mut entry, 4, 0x0010_2000);
        emit_const32(&mut entry, 5, 0x8022_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 3. Direct FromRdram write (direction = 1 -> rejected)
        emit_const32(&mut entry, 6, 1);
        emit_const32(&mut entry, 7, 0x0010_4000);
        emit_const32(&mut entry, 8, 0x8024_0000);
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000);
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);

        // 4. SRAM/FlashRAM device address 0x0800_0000 -> rejected
        emit_const32(&mut entry, 4, 0x0800_0000);
        emit_const32(&mut entry, 5, 0x8026_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 5. KSEG1 alias overlapping boot (0xa000_0400 -> physical 0x0000_0400) -> rejected
        emit_const32(&mut entry, 4, 0x0010_6000);
        emit_const32(&mut entry, 5, 0xa000_0400);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 6. Overlapping shared-slot siblings at 0x8028_0000 -> both withheld
        emit_const32(&mut entry, 4, 0x0010_8000);
        emit_const32(&mut entry, 5, 0x8028_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);
        emit_const32(&mut entry, 4, 0x0010_a000);
        emit_const32(&mut entry, 5, 0x8028_0000);
        emit_const32(&mut entry, 6, 0x2000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 7. Targeted bank with invalid MIPS instruction -> rejected by clean decode gate
        emit_const32(&mut entry, 4, 0x0010_e000);
        emit_const32(&mut entry, 5, 0x802a_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // Authoritative calls into #1 (valid), #3 (FromRdram), #4 (SRAM), #6 (shared), #7 (invalid)
        entry.push(jal(0x8020_0000));
        entry.push(NOP);
        entry.push(jal(0x8024_0000));
        entry.push(NOP);
        entry.push(jal(0x8026_0000));
        entry.push(NOP);
        entry.push(jal(0x8028_0000));
        entry.push(NOP);
        entry.push(jal(0x802a_0000));
        entry.push(NOP);
        entry.push(JR_RA);
        entry.push(i_type(0x09, 29, 29, 0x30));

        boot[..entry.len()].copy_from_slice(&entry);

        // 1-shot wrapper: dma(dev=$a0, dram=$a1, len=$a2)
        let wrapper = [
            i_type(0x09, 29, 29, -0x20),
            i_type(0x2b, 29, 31, 0x1c),
            r_type(4, 0, 7, 0x21),       // $a3 = dev
            r_type(0, 0, 6, 0x21),       // $a2 = OS_READ (0)
            i_type(0x2b, 29, 5, 0x10),   // sp+0x10 = dram
            jal(pi_va),                  // jal osPiStartDma
            i_type(0x2b, 29, 6, 0x14),   // delay: wait -- reg 6 was just zeroed! Use $t0!
            i_type(0x23, 29, 31, 0x1c),
            JR_RA,
            i_type(0x09, 29, 29, 0x20),
        ];
        // Fix wrapper so `$a2` (len) is stored before zeroing `$a2`:
        let mut wrapper = wrapper;
        wrapper[3] = i_type(0x2b, 29, 6, 0x14); // sp+0x14 = $a2 (len)
        wrapper[4] = i_type(0x2b, 29, 5, 0x10); // sp+0x10 = $a1 (dram)
        wrapper[5] = jal(pi_va);
        wrapper[6] = r_type(0, 0, 6, 0x21); // delay: $a2 = 0 (OS_READ)
        boot[wrapper_off..wrapper_off + wrapper.len()].copy_from_slice(&wrapper);

        let pi_body = pi_start_dma_body(pi_callee_va);
        boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
        boot[pi_off + 0x40] = JR_RA;

        let valid_fn = [JR_RA, NOP];
        let invalid_fn = [0xffff_ffffu32, NOP]; // undecodable MIPS word
        let (rom, mut db) = build_rom_with_proven_boot(
            &boot,
            &[
                (0x10_0000, &valid_fn),
                (0x10_4000, &valid_fn),
                (0x10_8000, &valid_fn),
                (0x10_a000, &valid_fn),
                (0x10_e000, &invalid_fn),
            ],
        );

        let report = scan_boot_pi_dma_banks(&rom, &mut db);
        assert_eq!(report.wrappers_verified, 1);
        // Candidates passing physical/ROM/direction/disjoint-from-boot: #1, #2, #6a, #6b, #7 = 5
        assert_eq!(report.candidate_loads, 5);
        assert_eq!(report.overlapping_candidates_withheld, 2);
        // Only #1 clears executable corroboration + clean decode!
        assert_eq!(report.admitted_banks, 1);
        let mappings = db.proven_rom_mappings();
        assert_eq!(mappings.len(), 2);
        assert!(mappings.iter().any(|f| matches!(
            f,
            Fact::RomMapping {
                bank,
                rom_start: 0x10_0000,
                rom_end: 0x10_1000,
                va_start: 0x8020_0000,
                va_end: 0x8020_1000,
                ..
            } if bank == "boot_pidma_0"
        )));
    }
}
