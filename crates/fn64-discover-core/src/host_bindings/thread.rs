//! `osCreateThread`, `osStartThread`, `osStopThread`, and thread-priority accessor
//! recognizers.

use super::core::{
    absolute_from_lui_offset, imm, is_addiu, is_bne, is_jr_ra, is_lui, is_lw, is_lw_at,
    is_move_addu, is_sh, is_store_opcode, jal_field, op, rd, rs, rt, HostBindingDiscoveryError,
    HostBindingSymbol,
};
use crate::cfg::{classify_control, region_target, ControlOp};
use crate::resolve::written_gpr;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreateThreadValue {
    Unknown,
    Zero,
    NonZeroConstant(i32),
    Thread,
    Id,
    Entry,
    Argument,
    StackArgument,
    Priority,
}

fn store_byte_range(opcode: u32, offset: i16) -> Option<(i32, i32)> {
    let off = i32::from(offset);
    match opcode {
        0x28 => Some((off, off + 1)),
        0x29 => Some((off, off + 2)),
        0x2b | 0x39 => Some((off, off + 4)),
        0x3d | 0x3f => Some((off, off + 8)),
        0x2a | 0x2e => {
            let aligned = off & !3;
            Some((aligned, aligned + 4))
        }
        0x2c | 0x2d => {
            let aligned = off & !7;
            Some((aligned, aligned + 8))
        }
        _ => None,
    }
}

fn known_const_value(value: CreateThreadValue) -> Option<i32> {
    match value {
        CreateThreadValue::Zero => Some(0),
        CreateThreadValue::NonZeroConstant(constant) => Some(constant),
        _ => None,
    }
}

#[derive(Clone)]
struct CreateThreadState {
    registers: [CreateThreadValue; 32],
    stack: BTreeMap<i16, CreateThreadValue>,
    fields: BTreeMap<(u32, i16), CreateThreadValue>,
    saw_late_call: bool,
    saw_stack_argument_load: bool,
}

const ERET: u32 = 0x4200_0018;

impl CreateThreadState {
    fn initial(stack_arg_offset: i16, priority_offset: i16) -> Self {
        let mut registers = [CreateThreadValue::Unknown; 32];
        registers[0] = CreateThreadValue::Zero;
        registers[4] = CreateThreadValue::Thread;
        registers[5] = CreateThreadValue::Id;
        registers[6] = CreateThreadValue::Entry;
        registers[7] = CreateThreadValue::Argument;
        let mut stack = BTreeMap::new();
        stack.insert(stack_arg_offset, CreateThreadValue::StackArgument);
        stack.insert(priority_offset, CreateThreadValue::Priority);
        Self {
            registers,
            stack,
            fields: BTreeMap::new(),
            saw_late_call: false,
            saw_stack_argument_load: false,
        }
    }

    fn step_plain(&mut self, word: u32) {
        match op(word) {
            opcode if let Some((start, end)) = store_byte_range(opcode, imm(word)) => {
                let source = self.registers[rt(word) as usize];
                if rs(word) == 29 {
                    self.stack.retain(|&slot_off, _| {
                        let ps = i32::from(slot_off);
                        let pe = ps + 4;
                        pe <= start || end <= ps
                    });
                    if opcode == 0x2b {
                        self.stack.insert(imm(word), source);
                    }
                } else if self.registers[rs(word) as usize] == CreateThreadValue::Thread {
                    self.fields.retain(|&(prev_op, prev_off), _| {
                        let Some((ps, pe)) = store_byte_range(prev_op, prev_off) else {
                            return false;
                        };
                        pe <= start || end <= ps
                    });
                    if matches!(opcode, 0x2b | 0x29) {
                        self.fields.insert((opcode, imm(word)), source);
                    }
                }
            }
            0x23 => {
                let value = if rs(word) == 29 {
                    let loaded = self
                        .stack
                        .get(&imm(word))
                        .copied()
                        .unwrap_or(CreateThreadValue::Unknown);
                    if loaded == CreateThreadValue::StackArgument {
                        self.saw_stack_argument_load = true;
                    }
                    loaded
                } else {
                    CreateThreadValue::Unknown
                };
                if rt(word) != 0 {
                    self.registers[rt(word) as usize] = value;
                }
            }
            0 => {
                let destination = rd(word) as usize;
                if destination != 0 {
                    self.registers[destination] =
                        if matches!(word & 0x3f, 0x21 | 0x25) && (rs(word) == 0 || rt(word) == 0) {
                            let source = if rs(word) == 0 { rt(word) } else { rs(word) };
                            self.registers[source as usize]
                        } else {
                            CreateThreadValue::Unknown
                        };
                }
            }
            0x09 => {
                if rt(word) != 0 {
                    self.registers[rt(word) as usize] = if rs(word) == 0 {
                        let constant = i32::from(imm(word));
                        if constant == 0 {
                            CreateThreadValue::Zero
                        } else {
                            CreateThreadValue::NonZeroConstant(constant)
                        }
                    } else {
                        CreateThreadValue::Unknown
                    };
                }
            }
            0x0d => {
                if rt(word) != 0 {
                    self.registers[rt(word) as usize] = if rs(word) == 0 {
                        let constant = i32::from(imm(word) as u16);
                        if constant == 0 {
                            CreateThreadValue::Zero
                        } else {
                            CreateThreadValue::NonZeroConstant(constant)
                        }
                    } else {
                        CreateThreadValue::Unknown
                    };
                }
            }
            0x0f => {
                if rt(word) != 0 {
                    self.registers[rt(word) as usize] = CreateThreadValue::Unknown;
                }
            }
            opcode
                if matches!(
                    opcode,
                    0x08 | 0x0a..=0x0c | 0x0e | 0x20..=0x27 | 0x30..=0x37
                ) =>
            {
                if rt(word) != 0 {
                    self.registers[rt(word) as usize] = CreateThreadValue::Unknown;
                }
            }
            _ => {
                if let Some(register) = written_gpr(word) {
                    self.registers[usize::from(register)] = CreateThreadValue::Unknown;
                }
            }
        }
    }

    fn clobber_caller_saved(&mut self) {
        for register in 2..=15 {
            self.registers[register] = CreateThreadValue::Unknown;
        }
        self.registers[24] = CreateThreadValue::Unknown;
        self.registers[25] = CreateThreadValue::Unknown;
        self.registers[31] = CreateThreadValue::Unknown;
    }

    fn is_complete(&self) -> bool {
        let sw = |offset| self.fields.get(&(0x2b, offset)).copied();
        let sh = |offset| self.fields.get(&(0x29, offset)).copied();
        self.saw_late_call
            && self.saw_stack_argument_load
            && sw(0) == Some(CreateThreadValue::Zero)
            && sw(4) == Some(CreateThreadValue::Priority)
            && sw(8) == Some(CreateThreadValue::Zero)
            && matches!(sh(0x10), Some(CreateThreadValue::NonZeroConstant(_)))
            && sh(0x12) == Some(CreateThreadValue::Zero)
            && sw(0x14) == Some(CreateThreadValue::Id)
            && sw(0x18) == Some(CreateThreadValue::Zero)
            && sw(0x38).is_some()
            && sw(0x3c) == Some(CreateThreadValue::Argument)
            && sw(0xf0).is_some()
            // The saved SP is the fifth argument minus the ABI call frame. The
            // exact subtraction schedule varies; requiring both context halves
            // plus the independently tagged fifth-argument load above avoids
            // baking one arithmetic sequence into this recognizer.
            && sw(0xf4).is_some()
            && sw(0x100).is_some()
            && sw(0x104).is_some()
            && sw(0x118).is_some()
            && sw(0x11c) == Some(CreateThreadValue::Entry)
            && sw(0x128).is_some()
            && sw(0x12c).is_some()
    }
}

fn is_create_thread_int_branch(word: u32, control: ControlOp) -> Option<bool> {
    if !matches!(
        control,
        ControlOp::UnconditionalBranch { .. }
            | ControlOp::UntakenBranch { link: false, .. }
            | ControlOp::Branch { link: false, .. }
            | ControlOp::BranchLikely { link: false, .. }
    ) {
        return None;
    }
    match op(word) {
        0x01 if matches!(rt(word), 0 | 1) => Some(false),
        0x01 if matches!(rt(word), 2 | 3) => Some(true),
        0x04 | 0x05 => Some(false),
        0x06 | 0x07 if rt(word) == 0 => Some(false),
        0x14 | 0x15 => Some(true),
        0x16 | 0x17 if rt(word) == 0 => Some(true),
        _ => None,
    }
}

fn create_thread_branch_feasibility(word: u32, state: &CreateThreadState) -> (bool, bool) {
    let lhs = known_const_value(state.registers[rs(word) as usize]);
    let rhs = known_const_value(state.registers[rt(word) as usize]);
    match op(word) {
        0x04 | 0x14 => {
            if rs(word) == rt(word) {
                (true, false)
            } else if let (Some(a), Some(b)) = (lhs, rhs) {
                (a == b, a != b)
            } else {
                (true, true)
            }
        }
        0x05 | 0x15 => {
            if rs(word) == rt(word) {
                (false, true)
            } else if let (Some(a), Some(b)) = (lhs, rhs) {
                (a != b, a == b)
            } else {
                (true, true)
            }
        }
        0x06 | 0x16 => match lhs {
            Some(a) => (a <= 0, a > 0),
            None => (true, true),
        },
        0x07 | 0x17 => match lhs {
            Some(a) => (a > 0, a <= 0),
            None => (true, true),
        },
        0x01 if matches!(rt(word), 0 | 2) => match lhs {
            Some(a) => (a < 0, a >= 0),
            None => (true, true),
        },
        0x01 => match lhs {
            Some(a) => (a >= 0, a < 0),
            None => (true, true),
        },
        _ => (false, false),
    }
}

pub(super) fn is_create_thread(words: &[u32]) -> bool {
    create_thread_matched_word_count(words).is_some()
}

pub(super) fn create_thread_matched_word_count(words: &[u32]) -> Option<usize> {
    const MIN_WORDS: usize = 42;
    const MAX_BRANCH_DEPTH: usize = 5;
    const MAX_BRANCH_SPLITS: usize = 31;

    if words.len() < MIN_WORDS || !is_addiu(words[0], 29, 29, imm(words[0])) || imm(words[0]) >= 0 {
        return None;
    }
    let frame_size = i32::from(imm(words[0])).unsigned_abs();
    let (Ok(stack_arg_offset), Ok(priority_offset)) = (
        i16::try_from(frame_size + 16),
        i16::try_from(frame_size + 20),
    ) else {
        return None;
    };

    let is_negative_frame_prologue =
        |word: u32| is_addiu(word, 29, 29, imm(word)) && imm(word) < 0;
    let is_plain_body_word = |word: u32| {
        classify_control(word) == ControlOp::Plain
            && word != ERET
            && !is_negative_frame_prologue(word)
    };

    struct CreateThreadWorkItem {
        index: usize,
        state: CreateThreadState,
        branch_depth: usize,
        /// Start of the skipped interval `branch_index + 2..index` for a taken
        /// forward branch. Checked lazily when `index` becomes the global
        /// minimum so no word at `>= matched_word_count` is ever inspected
        /// before an earlier return has been evaluated.
        skipped_prologue_from: Option<usize>,
    }

    let mut worklist = vec![CreateThreadWorkItem {
        index: 1,
        state: CreateThreadState::initial(stack_arg_offset, priority_offset),
        branch_depth: 0,
        skipped_prologue_from: None,
    }];
    let mut branch_splits = 0usize;

    // Topological sweep by increasing word index: every transition strictly
    // advances `index`, so returning `Some(k + 2)` guarantees zero words at
    // `>= k + 2` were inspected by any path.
    while let Some((best_pos, _)) = worklist
        .iter()
        .enumerate()
        .min_by_key(|(pos, item)| (item.index, *pos))
    {
        let CreateThreadWorkItem {
            index,
            mut state,
            branch_depth,
            skipped_prologue_from,
        } = worklist.remove(best_pos);

        if let Some(from) = skipped_prologue_from {
            if index >= words.len()
                || words[from..index]
                    .iter()
                    .any(|&mid| is_negative_frame_prologue(mid))
            {
                continue;
            }
        }

        let Some(&word) = words.get(index) else {
            continue;
        };
        let control = classify_control(word);
        match control {
            ControlOp::Plain => {
                if word == ERET || is_negative_frame_prologue(word) {
                    continue;
                }
                state.step_plain(word);
                worklist.push(CreateThreadWorkItem {
                    index: index + 1,
                    state,
                    branch_depth,
                    skipped_prologue_from: None,
                });
            }
            ControlOp::Jr { rs: 31 } => {
                let Some(&slot) = words.get(index + 1) else {
                    continue;
                };
                if !is_plain_body_word(slot) {
                    continue;
                }
                state.step_plain(slot);
                if index + 2 >= MIN_WORDS && state.is_complete() {
                    return Some(index + 2);
                }
            }
            ControlOp::Jal { .. } => {
                let Some(&slot) = words.get(index + 1) else {
                    continue;
                };
                if !is_plain_body_word(slot) {
                    continue;
                }
                state.saw_late_call |= index >= 24;
                // `jal` writes `$ra` before its delay slot executes.
                state.registers[31] = CreateThreadValue::Unknown;
                state.step_plain(slot);
                state.clobber_caller_saved();
                worklist.push(CreateThreadWorkItem {
                    index: index + 2,
                    state,
                    branch_depth,
                    skipped_prologue_from: None,
                });
            }
            _ if let Some(is_likely) = is_create_thread_int_branch(word, control) => {
                let Some(&slot) = words.get(index + 1) else {
                    continue;
                };
                if !is_plain_body_word(slot) {
                    continue;
                }
                let Some(target) = (index + 1).checked_add_signed(isize::from(imm(word))) else {
                    continue;
                };
                if target <= index + 1 {
                    continue;
                }
                let (can_take, can_fallthrough) = create_thread_branch_feasibility(word, &state);
                match (can_take, can_fallthrough) {
                    (true, false) => {
                        state.step_plain(slot);
                        worklist.push(CreateThreadWorkItem {
                            index: target,
                            state,
                            branch_depth,
                            skipped_prologue_from: Some(index + 2),
                        });
                    }
                    (false, true) => {
                        if !is_likely {
                            state.step_plain(slot);
                        }
                        worklist.push(CreateThreadWorkItem {
                            index: index + 2,
                            state,
                            branch_depth,
                            skipped_prologue_from: None,
                        });
                    }
                    (true, true) if !is_likely => {
                        state.step_plain(slot);
                        if target == index + 2 {
                            worklist.push(CreateThreadWorkItem {
                                index: index + 2,
                                state,
                                branch_depth,
                                skipped_prologue_from: None,
                            });
                        } else {
                            if branch_depth >= MAX_BRANCH_DEPTH
                                || branch_splits >= MAX_BRANCH_SPLITS
                            {
                                continue;
                            }
                            branch_splits += 1;
                            worklist.push(CreateThreadWorkItem {
                                index: index + 2,
                                state: state.clone(),
                                branch_depth: branch_depth + 1,
                                skipped_prologue_from: None,
                            });
                            worklist.push(CreateThreadWorkItem {
                                index: target,
                                state,
                                branch_depth: branch_depth + 1,
                                skipped_prologue_from: Some(index + 2),
                            });
                        }
                    }
                    (true, true) => {
                        if branch_depth >= MAX_BRANCH_DEPTH
                            || branch_splits >= MAX_BRANCH_SPLITS
                        {
                            continue;
                        }
                        branch_splits += 1;
                        let mut taken_state = state.clone();
                        taken_state.step_plain(slot);
                        worklist.push(CreateThreadWorkItem {
                            index: index + 2,
                            state,
                            branch_depth: branch_depth + 1,
                            skipped_prologue_from: None,
                        });
                        worklist.push(CreateThreadWorkItem {
                            index: target,
                            state: taken_state,
                            branch_depth: branch_depth + 1,
                            skipped_prologue_from: Some(index + 2),
                        });
                    }
                    (false, false) => {}
                }
            }
            _ => {}
        }
    }

    None
}

pub(super) fn is_start_thread(words: &[u32]) -> bool {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum V {
        Unknown,
        Thread,
        State,
        One,
        Two,
        Eight,
        Priority,
        SavedMask,
        Static,
    }

    if words.len() < 15 || !is_addiu(words[0], 29, 29, imm(words[0])) || imm(words[0]) >= 0 {
        return false;
    }
    let mut regs = [V::Unknown; 32];
    regs[4] = V::Thread;
    let mut spill = BTreeMap::new();
    let mut calls = 0usize;
    let mut saw_state_read = false;
    let mut compared_one = false;
    let mut compared_eight = false;
    let mut wrote_two = false;
    let mut inserted_thread = false;
    let mut priority_reads = 0usize;
    let mut priority_compare = false;
    let mut restored_interrupts = false;
    let mut returned = false;

    let mut index = 1;
    while index < words.len() {
        let word = words[index];
        if is_jr_ra(word) {
            returned = true;
            break;
        }
        if jal_field(word).is_some() {
            if let Some(&slot) = words.get(index + 1) {
                match op(slot) {
                    0 => {
                        if matches!(slot & 0x3f, 0x21 | 0x25) {
                            let source = if rt(slot) == 0 {
                                rs(slot)
                            } else if rs(slot) == 0 {
                                rt(slot)
                            } else {
                                0
                            };
                            if rd(slot) != 0 {
                                regs[rd(slot) as usize] = regs[source as usize];
                            }
                        }
                    }
                    0x23 => {
                        if rt(slot) != 0 {
                            regs[rt(slot) as usize] = if rs(slot) == 29 {
                                spill.get(&imm(slot)).copied().unwrap_or(V::Unknown)
                            } else if regs[rs(slot) as usize] == V::Thread && imm(slot) == 8 {
                                V::Static
                            } else {
                                V::Unknown
                            };
                        }
                    }
                    0x09 => {
                        if rt(slot) != 0 && regs[rs(slot) as usize] == V::Static {
                            regs[rt(slot) as usize] = V::Static;
                        }
                    }
                    _ => {}
                }
            }
            inserted_thread |= regs[5] == V::Thread;
            restored_interrupts |= calls > 0 && regs[4] == V::SavedMask;
            calls += 1;
            for caller_saved in (1usize..16).chain([24usize, 25, 31]) {
                regs[caller_saved] = V::Unknown;
            }
            regs[2] = if calls == 1 { V::SavedMask } else { V::Unknown };
            index += 2;
            continue;
        }
        match op(word) {
            0x2b => {
                if rs(word) == 29 {
                    spill.insert(imm(word), regs[rt(word) as usize]);
                }
            }
            0x29 => {
                if regs[rs(word) as usize] == V::Thread
                    && imm(word) == 0x10
                    && regs[rt(word) as usize] == V::Two
                {
                    wrote_two = true;
                }
            }
            0x23 => {
                if rt(word) != 0 {
                    regs[rt(word) as usize] = if rs(word) == 29 {
                        spill.get(&imm(word)).copied().unwrap_or(V::Unknown)
                    } else if imm(word) == 4 {
                        priority_reads += 1;
                        V::Priority
                    } else {
                        V::Unknown
                    };
                }
            }
            0x25 => {
                if rt(word) != 0 {
                    regs[rt(word) as usize] =
                        if regs[rs(word) as usize] == V::Thread && imm(word) == 0x10 {
                            saw_state_read = true;
                            V::State
                        } else {
                            V::Unknown
                        };
                }
            }
            0x09 | 0x0d => {
                if rt(word) != 0 {
                    regs[rt(word) as usize] = if rs(word) == 0 {
                        match imm(word) {
                            1 => V::One,
                            2 => V::Two,
                            8 => V::Eight,
                            _ => V::Unknown,
                        }
                    } else if regs[rs(word) as usize] == V::Static {
                        V::Static
                    } else {
                        V::Unknown
                    };
                }
            }
            0x0f => {
                if rt(word) != 0 {
                    regs[rt(word) as usize] = V::Static;
                }
            }
            0x04 | 0x05 => {
                let pair = (regs[rs(word) as usize], regs[rt(word) as usize]);
                compared_one |= matches!(pair, (V::State, V::One) | (V::One, V::State));
                compared_eight |= matches!(pair, (V::State, V::Eight) | (V::Eight, V::State));
            }
            0 => match word & 0x3f {
                0x20 | 0x21 | 0x25 => {
                    let value = if rt(word) == 0 {
                        regs[rs(word) as usize]
                    } else if rs(word) == 0 {
                        regs[rt(word) as usize]
                    } else {
                        V::Unknown
                    };
                    if rd(word) != 0 {
                        regs[rd(word) as usize] = value;
                    }
                }
                0x2a | 0x2b => {
                    priority_compare |= regs[rs(word) as usize] == V::Priority
                        && regs[rt(word) as usize] == V::Priority;
                    if rd(word) != 0 {
                        regs[rd(word) as usize] = V::Unknown;
                    }
                }
                0x08 | 0x09 => {}
                _ => {
                    if rd(word) != 0 {
                        regs[rd(word) as usize] = V::Unknown;
                    }
                }
            },
            0x02..=0x07 | 0x14..=0x17 | 0x01 => {}
            _ => {
                if rt(word) != 0 && !is_store_opcode(op(word)) {
                    regs[rt(word) as usize] = V::Unknown;
                }
            }
        }
        index += 1;
    }
    (returned
        && calls >= 4
        && saw_state_read
        && compared_one
        && compared_eight
        && wrote_two
        && inserted_thread
        && priority_reads >= 2
        && priority_compare
        && restored_interrupts)
        || is_start_thread_register_resident(words)
}

fn is_start_thread_register_resident(words: &[u32]) -> bool {
    words.len() >= 15
        && is_addiu(words[0], 29, 29, imm(words[0]))
        && imm(words[0]) < 0
        && is_move_addu(words[2], 16, 4)
        && jal_field(words[5]).is_some()
        && op(words[7]) == 0x25
        && rt(words[7]) == 3
        && rs(words[7]) == 16
        && imm(words[7]) == 0x10
        && is_addiu(words[9], 2, 0, 1)
        && op(words[10]) == 4
        && rs(words[10]) == 3
        && rt(words[10]) == 2
        && is_addiu(words[11], 2, 0, 8)
        && is_bne(words[12], 3, 2)
        && is_addiu(words[13], 2, 0, 2)
        && is_sh(words[14], 2, 16, 0x10)
}

pub(super) const CREATE_THREAD_MAX_WORDS: usize = 128;
pub(super) const GET_THREAD_PRI_WORDS: usize = 7;
pub(super) const SET_THREAD_PRI_WORDS: usize = 20;
pub(super) const START_THREAD_WORDS: usize = 84;
pub(super) const STOP_THREAD_WORDS: usize = 80;

/// Public libultra Functions Reference, `osStopThread`, and the Programming
/// Manual's "Thread Functions" section. The null path stops and dispatches.
/// Runnable and waiting arguments are stopped and dequeued; a stopped argument
/// leaves the thread alone. The paths share the interrupt-mask bracket.
pub(super) fn is_stop_thread(words: &[u32], pc: u32) -> bool {
    let Some(&first) = words.first() else {
        return false;
    };
    let frame = imm(first);
    if frame >= 0 || !is_addiu(first, 29, 29, frame) {
        return false;
    }
    let Some(return_index) = words.iter().position(|&word| is_jr_ra(word)) else {
        return false;
    };
    let Some(body) = words.get(..return_index + 2) else {
        return false;
    };
    let Some(current) = stop_thread_path(body, pc, frame, None) else {
        return false;
    };
    let Some(stopped) = stop_thread_path(body, pc, frame, Some(1)) else {
        return false;
    };
    let Some(runnable) = stop_thread_path(body, pc, frame, Some(2)) else {
        return false;
    };
    current.operation != runnable.operation
        && stop_thread_path(body, pc, frame, Some(8)).as_ref() == Some(&runnable)
        && [stopped, runnable]
            .into_iter()
            .all(|path| path.disable == current.disable && path.restore == current.restore)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopValue {
    Unknown,
    Word(u32),
    Stack(i32),
    Thread,
    ThreadQueue,
    GlobalThread,
    SavedMask,
}

#[derive(PartialEq, Eq)]
struct StopThreadCalls {
    disable: u32,
    operation: Option<u32>,
    restore: u32,
}

struct StopThreadPath {
    registers: [StopValue; 32],
    stack: BTreeMap<i32, StopValue>,
    thread_state: Option<u32>,
    read_state: bool,
    stopped: bool,
}

impl StopThreadPath {
    fn read(&self, register: u32) -> StopValue {
        self.registers[register as usize]
    }

    fn step(&mut self, word: u32, interrupts_disabled: bool) -> Option<()> {
        use StopValue as V;

        if classify_control(word) != ControlOp::Plain {
            return None;
        }
        let source = self.read(rs(word));
        let target = self.read(rt(word));
        let offset = i32::from(imm(word));
        let value = match (op(word), source) {
            (9, V::Stack(base)) => V::Stack(base + offset),
            (9, V::Word(base)) => V::Word(base.wrapping_add_signed(offset)),
            (9, _) if offset == 0 => source,
            (0x0a | 0x0b, V::Word(base)) => V::Word(u32::from(if op(word) == 0x0a {
                (base as i32) < offset
            } else {
                base < offset as u32
            })),
            (0x0c, V::Word(base)) => V::Word(base & u32::from(word as u16)),
            (0x0d, V::Word(base)) => V::Word(base | u32::from(word as u16)),
            (0x0f, _) => V::Word(word << 16),
            (0x21 | 0x25, V::Thread) if offset == 0x10 && interrupts_disabled => {
                self.read_state = true;
                V::Word(self.thread_state?)
            }
            (0x23, V::Thread) if offset == 0x08 => V::ThreadQueue,
            (0x23, V::Word(base)) if matches!(base >> 29, 4 | 5) => V::GlobalThread,
            (0x23, V::Stack(base)) => self
                .stack
                .get(&(base + offset))
                .copied()
                .unwrap_or(V::Unknown),
            (0x2b, V::Stack(base)) => {
                self.stack.insert(base + offset, target);
                return Some(());
            }
            (0x29, V::Thread | V::GlobalThread) if offset == 0x10 => {
                let expected = if self.thread_state.is_none() {
                    V::GlobalThread
                } else {
                    V::Thread
                };
                if !interrupts_disabled
                    || source != expected
                    || target != V::Word(1)
                    || self.stopped
                {
                    return None;
                }
                self.stopped = true;
                return Some(());
            }
            (0, _) if matches!(word & 0x3f, 0x20 | 0x21 | 0x25) => match (source, target) {
                (V::Word(0), value) | (value, V::Word(0)) => value,
                _ => V::Unknown,
            },
            _ => V::Unknown,
        };
        if let Some(register) = written_gpr(word) {
            self.registers[usize::from(register)] = value;
        }
        Some(())
    }
}

fn stop_thread_path(
    words: &[u32],
    pc: u32,
    frame: i16,
    thread_state: Option<u32>,
) -> Option<StopThreadCalls> {
    use StopValue as V;

    let mut path = StopThreadPath {
        registers: [V::Unknown; 32],
        stack: BTreeMap::new(),
        thread_state,
        read_state: false,
        stopped: false,
    };
    path.registers[0] = V::Word(0);
    path.registers[4] = V::Thread;
    path.registers[29] = V::Stack(i32::from(frame));
    let (mut disable, mut operation, mut restore) = (None, None, None);
    let mut checked_thread = false;
    let mut index = 1;
    while let Some(&word) = words.get(index) {
        let masked = disable.is_some() && restore.is_none();
        let opcode = op(word);
        let next = if matches!(opcode, 4 | 5 | 0x14 | 0x15) {
            let equal = match (path.read(rs(word)), path.read(rt(word))) {
                (V::Thread, V::Word(0)) | (V::Word(0), V::Thread) if masked => {
                    checked_thread = true;
                    thread_state.is_none()
                }
                (V::Word(left), V::Word(right)) => left == right,
                _ if rs(word) == rt(word) => true,
                _ => return None,
            };
            let taken = equal == matches!(opcode, 4 | 0x14);
            if taken || opcode < 0x14 {
                path.step(*words.get(index + 1)?, masked)?;
            }
            if taken {
                (index + 1).checked_add_signed(isize::from(imm(word)))?
            } else {
                index + 2
            }
        } else if opcode == 2 {
            path.step(*words.get(index + 1)?, masked)?;
            let target = region_target(pc + index as u32 * 4, word & 0x03ff_ffff);
            (target.checked_sub(pc)? / 4) as usize
        } else if let Some(target) = jal_field(word) {
            path.step(*words.get(index + 1)?, masked)?;
            let result = if disable.is_none() {
                disable = Some(target);
                V::SavedMask
            } else if !masked || disable == Some(target) || operation == Some(target) {
                return None;
            } else if path.read(4) == V::SavedMask {
                restore = Some(target);
                V::Unknown
            } else if operation.is_none()
                && path.stopped
                && (thread_state.is_none()
                    || (path.read(4), path.read(5)) == (V::ThreadQueue, V::Thread))
            {
                operation = Some(target);
                V::Unknown
            } else {
                return None;
            };
            for register in (1..16).chain([24, 25, 31]) {
                path.registers[register] = V::Unknown;
            }
            path.registers[2] = result;
            index + 2
        } else if is_jr_ra(word) {
            path.step(*words.get(index + 1)?, masked)?;
            let needs_operation = thread_state != Some(1);
            return (checked_thread
                && path.read_state == thread_state.is_some()
                && path.stopped == needs_operation
                && operation.is_some() == needs_operation
                && path.read(29) == V::Stack(0))
            .then_some(StopThreadCalls {
                disable: disable?,
                operation,
                restore: restore?,
            });
        } else {
            path.step(word, masked)?;
            index + 1
        };
        if next <= index {
            return None;
        }
        index = next;
    }
    None
}

/// `osGetThreadPri(OSThread* t = a0)`: a null `t` loads the running-thread
/// global, then the routine returns `t->priority` (`+4`). The return load sits
/// in the `jr ra` delay slot, or, in builds that leave delay slots unfilled,
/// just before `jr ra; nop`.
pub(super) fn is_get_thread_pri(words: &[u32]) -> bool {
    if words.len() < 6 {
        return false;
    }
    let load_priority = |word| is_lw_at(word, 2, 4, 4);
    let filled = is_jr_ra(words[4]) && load_priority(words[5]);
    let unfilled =
        words.len() >= 7 && load_priority(words[4]) && is_jr_ra(words[5]) && words[6] == 0;
    // `bnez a0` skips the null load and lands on word 4 in both shapes.
    is_bne(words[0], 4, 0)
        && imm(words[0]) == 3
        && words[1] == 0
        && is_lui(words[2], 4)
        && is_lw(words[3], 4, 4)
        && (filled || unfilled)
}

pub(super) fn is_set_thread_pri(words: &[u32]) -> bool {
    // `osSetThreadPri(OSThread* t = a0, OSPri pri = a1)` writes `pri` into a
    // thread's priority field (`+4`), short-circuits when it is already at that
    // priority, and reschedules by walking `__osRunQueue`. Two
    // register-allocation layouts occur: the 1998 register-resident build keeps
    // `pri` in callee-saved registers (the old positional match pinned
    // words[0..19] and regs 16/17/18/2); World Tour's 1997 build spills every
    // argument to the stack (`sw a1,44(sp)`) and reloads per use, so the
    // priority write lands outside that fixed window. Match the order-free ABI
    // facts, taint-tracking `a1` through moves and stack spill/reload.
    if words.len() < 20 {
        return false;
    }
    // Entry anchor: the routine establishes its own frame at word[0]; requiring
    // the stack adjust at the head rejects windows that begin mid-body.
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return false;
    }

    // `true` in slot `r` marks that register currently holds `pri` (a1), traced
    // through `move`/`addu $x,$zero,a1` and stack spill/reload.
    let mut pri_tag = [false; 32];
    pri_tag[5] = true; // a1 = pri on entry
    let mut pri_spill: BTreeMap<i16, bool> = BTreeMap::new();

    let mut wrote_priority_field = false; // `sw <pri>, +4(base)`
    let mut read_priority_field = false; // `lw <x>, +4(base)`
    let mut priority_field_reg = [false; 32]; // regs holding a `+4` field load
    let mut compared_priority = false; // `beq/bne` of pri-tagged vs a +4 read
    let mut loaded_run_queue = false; // `lui hi; lw x, lo(x)` global (__osRunQueue)
    let mut prev_lui_reg: Option<u32> = None;

    for &word in words {
        let opcode = op(word);
        match opcode {
            0x00 => {
                let funct = word & 0x3f;
                if funct == 0x21 || funct == 0x20 {
                    let (d, s, t) = (rd(word), rs(word), rt(word));
                    let src = if t == 0 {
                        Some(s)
                    } else if s == 0 {
                        Some(t)
                    } else {
                        None
                    };
                    match src {
                        Some(src) => {
                            pri_tag[d as usize] = pri_tag[src as usize];
                            priority_field_reg[d as usize] = false;
                        }
                        None => {
                            pri_tag[d as usize] = false;
                            priority_field_reg[d as usize] = false;
                        }
                    }
                }
                prev_lui_reg = None;
            }
            0x0f => {
                prev_lui_reg = Some(rt(word));
            }
            0x23 => {
                let (base, dst, off) = (rs(word), rt(word), imm(word));
                if base == 29 {
                    pri_tag[dst as usize] = *pri_spill.get(&off).unwrap_or(&false);
                    priority_field_reg[dst as usize] = false;
                } else if off == 4 {
                    read_priority_field = true;
                    priority_field_reg[dst as usize] = true;
                    pri_tag[dst as usize] = false;
                } else {
                    if prev_lui_reg == Some(base) {
                        loaded_run_queue = true;
                    }
                    priority_field_reg[dst as usize] = false;
                    pri_tag[dst as usize] = false;
                }
                if prev_lui_reg != Some(base) {
                    prev_lui_reg = None;
                }
            }
            0x2b => {
                let (base, src, off) = (rs(word), rt(word), imm(word));
                if base == 29 {
                    pri_spill.insert(off, pri_tag[src as usize]);
                } else if off == 4 && pri_tag[src as usize] {
                    wrote_priority_field = true;
                }
                prev_lui_reg = None;
            }
            0x04 | 0x05 => {
                let (a, b) = (rs(word), rt(word));
                let pri_vs_field = (pri_tag[a as usize] && priority_field_reg[b as usize])
                    || (pri_tag[b as usize] && priority_field_reg[a as usize]);
                if pri_vs_field {
                    compared_priority = true;
                }
                prev_lui_reg = None;
            }
            _ => {
                prev_lui_reg = None;
            }
        }
    }

    wrote_priority_field && read_priority_field && compared_priority && loaded_run_queue
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PriorityValue {
    Unknown,
    Thread,
    Priority,
    Upper(u32),
    Global(u32),
    Current(u32),
    Field(u32),
}

#[derive(Clone)]
struct PriorityState {
    regs: [PriorityValue; 32],
    stack: BTreeMap<i16, PriorityValue>,
}

impl PriorityState {
    fn join(&mut self, non_null: Self) -> Option<()> {
        use PriorityValue as V;

        let mut selected = None;
        let mut merge = |value: &mut V, other: V| {
            if let (V::Global(address), V::Thread) = (*value, other) {
                if selected
                    .replace(address)
                    .is_some_and(|prev| prev != address)
                {
                    return None;
                }
                *value = V::Current(address);
            } else if *value != other {
                *value = V::Unknown;
            }
            Some(())
        };
        for (value, other) in self.regs.iter_mut().zip(non_null.regs) {
            merge(value, other)?;
        }
        for (offset, value) in &mut self.stack {
            merge(
                value,
                non_null.stack.get(offset).copied().unwrap_or(V::Unknown),
            )?;
        }
        selected.map(|_| ())
    }
}

/// The catalog matcher only needs evidence of *some* global. For the scheduler
/// the null arm must replace the thread argument, and that pointer must supply
/// both the compared field and the destination of the priority store.
pub(super) fn set_thread_pri_global(words: &[u32]) -> Option<u32> {
    use PriorityValue as V;

    let mut state = PriorityState {
        regs: [V::Unknown; 32],
        stack: BTreeMap::new(),
    };
    state.regs[4] = V::Thread;
    state.regs[5] = V::Priority;
    let mut null_arm: Option<std::ops::Range<usize>> = None;
    let mut non_null = None;
    let mut compared = None;
    let mut call_slot = None;
    let mut last_slot = None;
    for (index, &word) in words.iter().enumerate().skip(1) {
        let (s, t) = (rs(word) as usize, rt(word) as usize);
        if let Some(ref arm) = null_arm {
            if index == arm.start {
                non_null = Some(state.clone());
            }
            if index == arm.end {
                let other = non_null.take()?;
                // The original structural fixture branches to the in-place
                // load itself. Its high half still belongs to the null arm.
                if is_lw(word, t as u32, t as u32) && other.regs[t] == V::Thread {
                    if let V::Upper(hi) = state.regs[t] {
                        state.regs[t] = V::Global(absolute_from_lui_offset(hi, imm(word)));
                        state.join(other)?;
                        continue;
                    }
                }
                state.join(other)?;
            }
        }
        let (source, target) = (state.regs[s], state.regs[t]);
        let offset = imm(word);
        let opcode = op(word);
        let control = classify_control(word);
        if control != ControlOp::Plain && classify_control(words[index - 1]) != ControlOp::Plain {
            return None;
        }
        match control {
            ControlOp::Jal { .. } if null_arm.is_none() => call_slot = Some(index + 1),
            ControlOp::Branch { .. } if opcode == 5 && null_arm.is_none() => {
                if !((source == V::Thread && t == 0) || (target == V::Thread && s == 0)) {
                    return None;
                }
                let join = (index + 1).checked_add_signed(isize::from(offset))?;
                if join <= index + 2 || join >= words.len() {
                    return None;
                }
                null_arm = Some(index + 2..join);
            }
            ControlOp::Branch { .. } if matches!(opcode, 4 | 5) => {
                match (source, target) {
                    (V::Priority, V::Field(address)) | (V::Field(address), V::Priority) => {
                        compared = Some(address);
                    }
                    // A later reschedule branch can carry the store in its delay slot.
                    _ if compared.is_some() => last_slot = Some(index + 1),
                    _ => return None,
                }
            }
            ControlOp::Plain => {}
            _ => return None,
        }
        let value = match (opcode, source) {
            (0, _) if matches!(word & 63, 0x20 | 0x21 | 0x25) && t == 0 => source,
            (0, _) if matches!(word & 63, 0x20 | 0x21 | 0x25) && s == 0 => target,
            (0x0f, _) if s == 0 => V::Upper(word),
            (0x23, _) if s == 29 => state.stack.get(&offset).copied().unwrap_or(V::Unknown),
            (0x23, V::Upper(hi)) if non_null.is_some() => {
                V::Global(absolute_from_lui_offset(hi, offset))
            }
            (0x23, V::Current(address)) if offset == 4 => V::Field(address),
            (0x2b, V::Current(address)) if target == V::Priority && offset == 4 => {
                return compared.filter(|&value| value == address);
            }
            _ => V::Unknown,
        };
        if opcode == 0x2b && s == 29 {
            state.stack.insert(offset, target);
        } else if let Some(r) = written_gpr(word) {
            if r == 29 {
                return None;
            }
            state.regs[usize::from(r)] = value;
        }
        if call_slot == Some(index) {
            for r in (1..16).chain([24, 25, 31]) {
                state.regs[r] = V::Unknown;
            }
            call_slot = None;
        }
        if last_slot == Some(index) {
            return None;
        }
    }
    None
}

/// Every address in `words` whose body satisfies the public `osCreateThread`
/// contract, ascending. Linked duplicates and dead copies are all reported.
fn all_create_thread_matches(words: &[u32], va_start: u32) -> Vec<u32> {
    const MIN_WORDS: usize = 42;
    let mut candidates = (0..=words.len().saturating_sub(MIN_WORDS))
        .filter_map(|index| {
            let end = words.len().min(index + CREATE_THREAD_MAX_WORDS);
            is_create_thread(&words[index..end])
                .then(|| va_start.checked_add(u32::try_from(index).ok()?.checked_mul(4)?))?
        })
        .collect::<Vec<_>>();
    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

/// Host shimming replaces one guest body, so it refuses anything but a single
/// match across the whole image.
pub(super) fn unique_create_thread_match(
    words: &[u32],
    va_start: u32,
) -> Result<u32, HostBindingDiscoveryError> {
    let candidates = all_create_thread_matches(words, va_start);
    match candidates.as_slice() {
        [address] => Ok(*address),
        _ => Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
            symbol: HostBindingSymbol::OsCreateThread,
            candidates,
        }),
    }
}
