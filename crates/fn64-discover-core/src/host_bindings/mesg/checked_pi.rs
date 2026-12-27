//! Diagnostic builds of the public libultra osPiStartDma ABI. Each rejected
//! argument calls the same reporter and returns -1 through the manager exit.

use super::{pi_dma_path, MesgAbiState};
use crate::host_bindings::core::{
    absolute_from_lui_offset, imm, is_addiu, is_andi, is_beq, is_bne, is_jr_ra, is_lui, is_lw,
    is_lw_at, jal_field, op, rs, rt,
};

pub(super) fn temporary(reg: u32) -> bool {
    matches!(reg, 2 | 3 | 8..=15 | 24 | 25)
}

fn guard_load(word: u32, slot: i16) -> bool {
    temporary(rt(word)) && is_lw_at(word, rt(word), 29, slot)
}

fn enum_guard(words: &[u32], slot: i16) -> bool {
    let &[load, zero, 0, one, equal, 0] = words else {
        return false;
    };
    guard_load(load, slot)
        && is_beq(zero, rt(load), 0)
        && imm(zero) == 10
        && is_addiu(one, 1, 0, 1)
        && is_beq(equal, rt(load), 1)
        && imm(equal) == 7
}

fn alignment_guard(words: &[u32], slot: i16, mask: u16) -> bool {
    let &[load, and, aligned, 0] = words else {
        return false;
    };
    guard_load(load, slot)
        && temporary(rt(and))
        && is_andi(and, rt(and), rt(load), mask)
        && is_beq(aligned, rt(and), 0)
        && imm(aligned) == 7
}

fn length_guard(words: &[u32], slot: i16) -> bool {
    let &[load, zero, 0, high, low, less, valid, 0] = words else {
        return false;
    };
    guard_load(load, slot)
        && is_beq(zero, rt(load), 0)
        && imm(zero) == 6
        && is_lui(high, 1)
        && imm(high) == 0x100
        && op(low) == 13
        && rs(low) == 1
        && rt(low) == 1
        && imm(low) == 1
        && less == (rt(load) << 21 | 1 << 16 | 1 << 11 | 0x2b)
        && is_bne(valid, 1, 0)
        && imm(valid) == 7
}

pub(super) fn matches(words: &[u32], pc: u32, entry: &MesgAbiState, frame: i16) -> Option<()> {
    let size = frame.checked_neg()?;
    if size % 8 != 0 || size > i16::MAX - 24 {
        return None;
    }
    let mut state = entry.clone();
    let mut saves = [None; 32];
    let mut args = 0;
    let mut i = 1;
    while op(*words.get(i)?) == 0x2b {
        let word = words[i];
        let reg = rt(word) as usize;
        let offset = imm(word);
        if rs(word) != 29 || offset % 4 != 0 {
            return None;
        }
        match reg {
            4..=7 if offset == size + (reg as i16 - 4) * 4 => args |= 1 << reg,
            16..=23 | 31 if offset >= 16 && offset <= size - 4 => {
                if saves.contains(&Some(offset)) || saves[reg].replace(offset).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
        state.step(word);
        i += 1;
    }
    let &[hi, load, branch, 0, code, call, slot, exit, failed] = words.get(i..i + 9)? else {
        return None;
    };
    let reg = rt(hi);
    let address = absolute_from_lui_offset(hi, imm(load));
    let phys = crate::hardware_address::direct_mapped_physical_address(address)?;
    if args != 0xf0
        || saves[31].is_none()
        || !temporary(reg)
        || !is_lui(hi, reg)
        || !is_lw(load, reg, reg)
        || phys % 4 != 0
        || phys >= fn64_cpu_runtime::RDRAM_LEN as u32
        || !is_bne(branch, reg, 0)
        || imm(branch) != 6
        || !is_addiu(code, 4, 0, imm(code))
        || imm(code) <= 0
        || !matches!(slot, 0x2821 | 0x2825)
        || !is_beq(exit, 0, 0)
        || imm(exit) <= 0
        || !is_addiu(failed, 2, 0, -1)
    {
        return None;
    }
    let reporter = jal_field(call)?;
    let epilogue = i + 8 + imm(exit) as usize;
    i += 9;
    for (arg, width) in [(4, 6), (8, 6), (12, 4), (16, 4), (20, 4), (20, 8)] {
        let offset = size + arg;
        let check = words.get(i..i + width)?;
        let valid = match arg {
            4 | 8 => enum_guard(check, offset),
            16 => alignment_guard(check, offset, 7),
            20 if width == 8 => length_guard(check, offset),
            _ => alignment_guard(check, offset, 1),
        };
        i += width;
        let &[id, count, report, value, jump, result] = words.get(i..i + 6)? else {
            return None;
        };
        if !valid
            || !is_addiu(id, 4, 0, imm(id))
            || imm(id) <= 0
            || !is_addiu(count, 5, 0, 1)
            || jal_field(report) != Some(reporter)
            || !is_lw_at(value, 6, 29, offset)
            || !is_beq(jump, 0, 0)
            || (i + 5).checked_add_signed(isize::from(imm(jump))) != Some(epilogue)
            || result != failed
        {
            return None;
        }
        i += 6;
    }
    let mut end = epilogue;
    while op(*words.get(end)?) == 0x23 {
        let word = words[end];
        if rs(word) != 29 || saves[rt(word) as usize].take() != Some(imm(word)) {
            return None;
        }
        end += 1;
    }
    if saves.iter().any(Option::is_some)
        || !is_jr_ra(*words.get(end)?)
        || !is_addiu(*words.get(end + 1)?, 29, 29, size)
    {
        return None;
    }
    let request = words.get(..epilogue)?;
    // Only follow request construction, ending at the priority dispatch.
    // The compact path also accepts a call after the last required field.
    let dispatch = (i..epilogue).find(|&j| {
        let word = words[j];
        is_bne(word, rs(word), 1)
            && temporary(rs(word))
            && is_addiu(words[j - 1], 1, 0, 1)
            && is_lw_at(words[j - 2], rs(word), 29, size + 4)
    })?;
    if imm(words[dispatch]) <= 1
        || dispatch + 1 + imm(words[dispatch]) as usize >= epilogue
        || words.get(dispatch + 1) != Some(&0)
        || dispatch < i + 2
        || !request[i..dispatch - 2]
            .iter()
            .enumerate()
            .all(|(offset, &word)| match op(word) {
                0 => word == 0,
                9 => temporary(rt(word)) && rs(word) == 0 && matches!(imm(word), 11 | 12),
                0x23 => temporary(rt(word)) && rs(word) == 29,
                0x28 | 0x29 | 0x2b => temporary(rs(word)),
                4 | 5 => {
                    imm(word) > 0
                        && i + offset + 1 + imm(word) as usize <= dispatch - 2
                        && !matches!(op(words[i + offset + 1]), 4 | 5)
                }
                _ => false,
            })
    {
        return None;
    }
    [false, true]
        .into_iter()
        .all(|write| {
            pi_dma_path(
                &request[..dispatch + 2],
                pc,
                &state,
                i,
                true,
                write,
                Some(dispatch),
            )
        })
        .then_some(())
}
