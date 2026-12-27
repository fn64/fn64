//! A restricted writer-closed image proof. "No store with this displacement"
//! cannot exclude an indirect store, a DMA doorbell, or a KSEG alias.
use crate::cfg::{BlockTerminator, Cfg};
use crate::closure::concrete_successors;
use crate::hardware_address::direct_mapped_physical_span;
use fn64_cpu_runtime::{decode, Instruction::*};
use std::collections::BTreeSet;

fn word(bytes: &[u8], start: u32, pc: u32) -> Option<u32> {
    let off = pc.checked_sub(start)? as usize;
    Some(u32::from_be_bytes(
        bytes.get(off..off + 4)?.try_into().ok()?,
    ))
}

fn zero_guard(bytes: &[u8], start: u32, block: &crate::cfg::BasicBlock) -> Option<(u32, bool)> {
    let branch = block.end_va.checked_sub(8)?;
    let (reg, taken) = match decode(word(bytes, start, branch)?) {
        Beq { rs, rt: 0, .. } | Beq { rs: 0, rt: rs, .. } => (rs, true),
        Bne { rs, rt: 0, .. } | Bne { rs: 0, rt: rs, .. } => (rs, false),
        _ => return None,
    };
    let mut load = branch.checked_sub(4)?;
    if matches!(decode(word(bytes, start, load)?), Addiu { rt: 29, rs: 29, .. } if reg != 29) {
        load = load.checked_sub(4)?;
    }
    let high = load.checked_sub(4)?;
    if high < block.start_va || reg == 0 {
        return None;
    }
    let Lui { rt, imm } = decode(word(bytes, start, high)?) else {
        return None;
    };
    let Lw {
        rt: loaded,
        base,
        off,
    } = decode(word(bytes, start, load)?)
    else {
        return None;
    };
    let addr = (u32::from(imm) << 16).wrapping_add_signed(i32::from(off));
    (base == rt
        && base != 0
        && loaded == reg
        && addr.is_multiple_of(4)
        && word(bytes, start, addr)? == 0)
        .then_some((addr, taken))
}

/// The supported writer inventory is intentionally closed: no store of any
/// width (including MMIO initiators), alternate image or unresolved transfer.
/// Check delay words as well as primary words. A future richer alias proof
/// must discharge open writers before admitting images outside this subset.
pub(super) fn refine(cfg: &mut Cfg, bytes: &[u8], start: u32) {
    let Some(end) = start.checked_add(bytes.len() as u32) else {
        return;
    };
    let Some(pa) = direct_mapped_physical_span(start, end) else {
        return;
    };
    if pa.start < 0x400
        || pa.end > super::MAX_PHYSICAL_RDRAM_BYTES
        || !cfg.indirect_sites.is_empty()
        || !cfg.plain_delay_entry_aliases.is_empty()
        || !cfg.unsupported_delay_entries.is_empty()
        || !cfg.rejected_transfer_targets.is_empty()
    {
        return;
    }
    let mut candidates = Vec::new();
    for block in &cfg.blocks {
        if !matches!(
            block.terminator,
            BlockTerminator::Fallthrough { .. }
                | BlockTerminator::Tail { .. }
                | BlockTerminator::Call { .. }
                | BlockTerminator::UnconditionalBranch { .. }
                | BlockTerminator::UntakenBranch { .. }
                | BlockTerminator::Branch { .. }
                | BlockTerminator::BranchLikely { .. }
                | BlockTerminator::Return
        ) {
            return;
        }
        if !matches!(
            block.terminator,
            BlockTerminator::Branch { link: false, .. }
        ) {
            continue;
        }
        if let Some((address, taken)) = zero_guard(bytes, start, block) {
            candidates.push((block.start_va, address, taken));
        }
    }
    if candidates.is_empty() {
        return;
    }
    let mut escapes = BTreeSet::new();
    for chunk in bytes.chunks_exact(4) {
        let w = u32::from_be_bytes(chunk.try_into().unwrap());
        match w >> 26 {
            0x28..=0x2f | 0x38..=0x3f | 0x10 => return,
            8 | 9 | 13 | 24 | 25 => {
                escapes.insert(w as u16 & !3);
            }
            _ => {}
        }
        if w & 0x1fff_ffff < super::MAX_PHYSICAL_RDRAM_BYTES {
            escapes.insert(w as u16 & !3);
        }
    }
    for (site, address, taken) in candidates {
        if escapes.contains(&(address as u16)) {
            continue;
        }
        let Some(guard) = cfg.blocks.iter().find(|b| b.start_va == site) else {
            continue;
        };
        let BlockTerminator::Branch {
            target,
            fallthrough,
            ..
        } = guard.terminator
        else {
            continue;
        };
        let dead = if taken { fallthrough } else { target };
        let Some(call) = cfg.blocks.iter().find(|b| b.start_va == dead) else {
            continue;
        };
        if target == fallthrough
            || cfg.proven_roots.contains(&dead)
            || cfg.blocks.iter().any(|b| {
                b.start_va != dead
                    && concrete_successors(b)
                        .iter()
                        .any(|edge| !(start..end).contains(&edge.destination_va))
            })
            || call.end_va - dead != 8
            || !matches!(call.terminator, BlockTerminator::Call { target, .. }
                if !(start..end).contains(&target))
            || cfg.blocks.iter().any(|b| {
                b.start_va != site
                    && concrete_successors(b)
                        .iter()
                        .any(|edge| edge.destination_va == dead)
            })
        {
            continue;
        }
        let guard = cfg.blocks.iter_mut().find(|b| b.start_va == site).unwrap();
        guard.terminator = if taken {
            BlockTerminator::UnconditionalBranch { target }
        } else {
            BlockTerminator::UntakenBranch {
                fallthrough,
                likely: false,
                link: false,
            }
        };
        cfg.blocks.retain(|b| b.start_va != dead);
        cfg.direct_calls.retain(|(pc, _)| *pc != dead);
        cfg.word_class.remove(&dead);
        cfg.word_class.remove(&(dead + 4));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfg::build_cfg;

    #[test]
    fn zero_guard_rejects_store_escape_delay_slot_and_other_entries() {
        let start = 0x8000_1000;
        let run = |branch, value, delay, competing| {
            let mut words = vec![
                0x3c10_8000u32,
                0x8e02_1040,
                branch,
                delay,
                0x0c08_0000,
                0,
                0x03e0_0008,
                0,
                0x0c08_0000,
                0,
                0x03e0_0008,
                0,
            ];
            if branch >> 26 == 5 {
                words[4] = 0x03e0_0008;
            }
            words.resize(16, 0);
            words.push(value);
            let bytes = words
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>();
            let mut roots = vec![start];
            if competing {
                roots.push(start + 16);
            }
            let mut cfg = build_cfg("boot", &bytes, start, &roots);
            refine(&mut cfg, &bytes, start);
            cfg.direct_calls
        };
        let beq = 0x1040_0003;
        assert!(run(beq, 0, 0, false).is_empty());
        assert_eq!(run(beq, 1, 0, false).len(), 1);
        assert_eq!(run(beq, 0, 0, true).len(), 1);
        for delay in [
            0xae00_1040,
            0xa200_1043,
            0xb600_1040,
            0xfe00_1040,
            0xac80_0000,
            0x2604_1040,
            0x3604_1040,
        ] {
            assert_eq!(run(beq, 0, delay, false).len(), 1);
        }
        assert_eq!(run(0x1440_0005, 1, 0, false).len(), 1);
        assert!(run(0x1440_0005, 0, 0, false).is_empty());
    }
}
