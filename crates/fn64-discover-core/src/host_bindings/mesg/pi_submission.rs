//! Direct PI call argument proof through o32 spills and cache maintenance.
use super::{checked_pi::temporary, MesgAbiState};
use crate::host_bindings::core::{imm, jal_field, op, resolve_call_value, rs, rt, CallValue};

// A cache-maintenance leaf can branch or loop. On every returning path it
// preserves memory, the stack pointer and link, and writes only temporaries.
fn cache_leaf(words: &[u32]) -> bool {
    let mut pending = vec![0usize];
    let mut seen = [false; 64];
    let mut returned = false;
    let mut cache = false;
    while let Some(i) = pending.pop() {
        let Some(&word) = words.get(i) else {
            return false;
        };
        if i >= seen.len() {
            return false;
        }
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        if word == 0x03e0_0008 {
            if words.get(i + 1) != Some(&0) {
                return false;
            }
            returned = true;
        } else if matches!(op(word), 4..=6) {
            let Some(target) = (i + 1).checked_add_signed(isize::from(imm(word))) else {
                return false;
            };
            if !words.get(i + 1).is_some_and(|&slot| leaf_arithmetic(slot)) {
                return false;
            }
            pending.extend([target, i + 2]);
        } else {
            if op(word) == 0x2f && matches!(rt(word), 1 | 17 | 21) {
                cache = true;
            } else if !leaf_arithmetic(word) {
                return false;
            }
            pending.push(i + 1);
        }
    }
    cache && returned
}

fn leaf_arithmetic(word: u32) -> bool {
    let dest = match op(word) {
        0 if matches!(word & 0x7ff, 0x21 | 0x23 | 0x25 | 0x2b) => super::rd(word),
        9 | 12 | 15 => rt(word),
        _ => return word == 0,
    };
    temporary(dest) || dest == 1
}

/// Prove just the direct submission at the end of a dominating call chain.
/// No return, completion or loop summary is inferred past that instruction.
pub(crate) fn spills_read_arguments(prefix: &[u32], base: u32, image: &[u32]) -> Option<()> {
    use super::MesgAbiValue as V;
    let frame = super::framed_entry(prefix)?;
    let size = frame.checked_neg()?;
    if !(56..=1024).contains(&size) || size % 8 != 0 {
        return None;
    }
    let mut state = MesgAbiState::new(frame, &[V::DeviceAddress, V::DramAddress, V::ByteCount]);
    let mut saw_cache = false;
    let mut save = None;
    let mut queue = None;
    let mut i = 1;
    let last = prefix.len().checked_sub(2)?;
    while i < prefix.len() {
        let word = prefix[i];
        if i == last {
            jal_field(word)?;
        } else if let Some(target) = super::jal_target(word, base) {
            let helper = (target.checked_sub(base)? / 4) as usize;
            if saw_cache || i + 1 >= last || !cache_leaf(image.get(helper..)?) {
                return None;
            }
            let delay = prefix[i + 1];
            if !leaf_move(delay) {
                return None;
            }
            state.step(delay);
            if state.read(4) != V::DramAddress || state.read(5) != V::ByteCount {
                return None;
            }
            state.clobber_call(V::Unknown);
            saw_cache = true;
            i += 1;
        } else {
            match op(word) {
                0 if leaf_move(word) => {}
                9 | 15 if rt(word) != 29 && rt(word) != 31 => {}
                0x23 | 0x2b
                    if rs(word) == 29
                        && imm(word) % 4 == 0
                        && (16..=size + 8).contains(&imm(word))
                        && rt(word) != 29 =>
                {
                    if op(word) == 0x2b && imm(word) == 24 {
                        let CallValue::Constant(address) =
                            resolve_call_value(prefix, 1, i, rt(word), 0)
                        else {
                            return None;
                        };
                        let phys =
                            crate::hardware_address::direct_mapped_physical_address(address)?;
                        if phys % 4 != 0
                            || phys + 24 > fn64_cpu_runtime::RDRAM_LEN as u32
                            || queue.replace(phys).is_some()
                        {
                            return None;
                        }
                    }
                    if rt(word) == 31
                        && (op(word) != 0x2b
                            || saw_cache
                            || imm(word) < 28
                            || imm(word) >= size
                            || save.replace(imm(word)).is_some())
                    {
                        return None;
                    }
                }
                _ => return None,
            }
            state.step(word);
        }
        i += 1;
    }
    let V::Stack(message) = state.read(4) else {
        return None;
    };
    let slot = |offset| state.stack.get(&(i32::from(frame) + offset)).copied();
    (saw_cache
        && queue.is_some()
        && message >= i32::from(frame) + 28
        && message <= -24
        && message % 4 == 0
        && i32::from(save?) + i32::from(frame) < message
        && state.read(5) == V::Literal(0)
        && state.read(6) == V::Literal(0)
        && state.read(7) == V::DeviceAddress
        && slot(16) == Some(V::DramAddress)
        && slot(20) == Some(V::ByteCount))
    .then_some(())
}

fn leaf_move(word: u32) -> bool {
    word == 0
        || (op(word) == 0
            && matches!(word & 0x7ff, 0x21 | 0x25)
            && !matches!(super::rd(word), 29 | 31)
            && rt(word) == 0)
}
