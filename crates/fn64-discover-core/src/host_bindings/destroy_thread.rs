//! Presence of a guest `osDestroyThread`.
//!
//! Public libultra Functions Reference, `osDestroyThread`: a null argument
//! names the running thread; the thread leaves its queue and the active-thread
//! list, and destroying the running thread dispatches the next one. The list
//! is linked through `OSThread::tlnext` (`+12`) and ends at the sentinel whose
//! `priority` (`+4`) is `-1`. Unlinking is what tells this routine apart:
//! `t->tlnext` is stored either into the list-head global or into a
//! predecessor's `tlnext`, inside a walk that stops at the `-1` sentinel.
//! `osCreateThread` links the other way (the thread into the head) and
//! `__osDequeueThread` walks `next` (`+0`). Only presence is recognized; the
//! guest copy edits the guest's thread lists, which the host kernel does not
//! keep ([`super::choose_kernel_authority`]).

use super::core::{imm, is_addiu, is_jr_ra, jal_field, op, rs, rt};
use crate::resolve::written_gpr;
use std::collections::BTreeMap;

pub(super) const DESTROY_THREAD_WORDS: usize = 128;

const TLNEXT: i16 = 12;
const PRIORITY: i16 = 4;
const SENTINEL_PRIORITY: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Value {
    Unknown,
    Word(u32),
    Stack(i32),
    /// The argument, or the running thread it defaults to.
    Thread,
    /// A word loaded from a kernel-segment global.
    Global,
    /// `t->tlnext`.
    ThreadLink,
    /// An active-list entry reached through `tlnext`.
    Node,
    NodePriority,
    /// The upper half of a global address written over the thread after its
    /// null check, on the way to loading `__osRunningThread` in place.
    DefaultBase(u32),
}

struct State {
    registers: [Value; 32],
    stack: BTreeMap<i32, Value>,
    /// Set by a branch on `t == NULL`: the next global written over the
    /// thread is `__osRunningThread` defaulting it.
    null_checked: bool,
    /// Registers that held `-1` on any path; a `beql`/`bnel` delay slot can
    /// set the sentinel on the walk's path only, which a linear scan later
    /// overwrites on the head's path.
    sentinel_registers: u32,
    unlinked_head: bool,
    unlinked_inner: bool,
    walked_to_sentinel: bool,
}

fn kernel_segment(address: u32) -> bool {
    matches!(address >> 29, 4 | 5)
}

impl State {
    /// `t = t ? t : __osRunningThread` writes a global over the argument; both
    /// arms name the thread being destroyed.
    fn merge(&mut self, old: Value, new: Value) -> Value {
        use Value as V;

        match (old, new) {
            (V::Thread | V::DefaultBase(_), V::Word(base))
                if self.null_checked && kernel_segment(base) =>
            {
                V::DefaultBase(base)
            }
            (V::Thread | V::DefaultBase(_), V::Global) if self.null_checked => {
                self.null_checked = false;
                V::Thread
            }
            _ => new,
        }
    }

    fn read(&self, register: u32) -> Value {
        self.registers[register as usize]
    }

    fn write(&mut self, register: u8, value: Value) {
        if value == Value::Word(SENTINEL_PRIORITY) {
            self.sentinel_registers |= 1 << register;
        }
        if register != 0 {
            let old = self.registers[usize::from(register)];
            self.registers[usize::from(register)] = self.merge(old, value);
        }
    }

    fn clobber_call(&mut self) {
        for caller_saved in (1..16).chain([24, 25, 31]) {
            self.registers[caller_saved] = Value::Unknown;
        }
    }

    fn holds_sentinel(&self, register: u32) -> bool {
        self.read(register) == Value::Word(SENTINEL_PRIORITY)
            || self.sentinel_registers & (1 << register) != 0
    }

    /// Record the unlink evidence `word` carries, in the state before it runs.
    fn observe(&mut self, word: u32) {
        use Value as V;

        let (source, target) = (self.read(rs(word)), self.read(rt(word)));
        match op(word) {
            0x2b => match (source, imm(word), target) {
                (V::Word(base), offset, V::ThreadLink)
                    if kernel_segment(base.wrapping_add_signed(i32::from(offset))) =>
                {
                    self.unlinked_head = true;
                }
                (V::Global | V::Node, TLNEXT, V::ThreadLink) => self.unlinked_inner = true,
                _ => {}
            },
            4 | 5 | 0x14 | 0x15 => {
                if matches!(
                    (source, target),
                    (V::Thread, V::Word(0)) | (V::Word(0), V::Thread)
                ) {
                    self.null_checked = true;
                }
                if (source == V::NodePriority && self.holds_sentinel(rt(word)))
                    || (target == V::NodePriority && self.holds_sentinel(rs(word)))
                {
                    self.walked_to_sentinel = true;
                }
            }
            _ => {}
        }
    }

    fn step(&mut self, word: u32) {
        use Value as V;

        self.observe(word);
        let address = |value| match value {
            V::DefaultBase(base) => V::Word(base),
            value => value,
        };
        let source = address(self.read(rs(word)));
        let target = self.read(rt(word));
        let offset = imm(word);
        let value = match op(word) {
            0x09 => match (source, offset) {
                (V::Word(base), offset) => V::Word(base.wrapping_add_signed(i32::from(offset))),
                (V::Stack(base), offset) => V::Stack(base + i32::from(offset)),
                (value, 0) => value,
                _ => V::Unknown,
            },
            0x0d => match source {
                V::Word(base) => V::Word(base | (word & 0xffff)),
                _ => V::Unknown,
            },
            0x0f => V::Word(word << 16),
            0x23 => match (source, offset) {
                (V::Stack(base), offset) => self
                    .stack
                    .get(&(base + i32::from(offset)))
                    .copied()
                    .unwrap_or(V::Unknown),
                (V::Word(base), offset)
                    if kernel_segment(base.wrapping_add_signed(i32::from(offset))) =>
                {
                    V::Global
                }
                (V::Thread, TLNEXT) => V::ThreadLink,
                (V::Global | V::Node, TLNEXT) => V::Node,
                (V::Global | V::Node, PRIORITY) => V::NodePriority,
                _ => V::Unknown,
            },
            0x2b => {
                if let V::Stack(base) = source {
                    let slot = base + i32::from(offset);
                    let old = self.stack.get(&slot).copied().unwrap_or(V::Unknown);
                    let value = self.merge(old, target);
                    self.stack.insert(slot, value);
                }
                return;
            }
            0 if matches!(word & 0x3f, 0x20 | 0x21 | 0x25) => match (source, target) {
                (V::Word(0), value) | (value, V::Word(0)) => value,
                _ => V::Unknown,
            },
            _ => V::Unknown,
        };
        if let Some(register) = written_gpr(word) {
            self.write(register, value);
        }
    }
}

pub(super) fn is_destroy_thread(words: &[u32]) -> bool {
    use Value as V;

    let Some(&first) = words.first() else {
        return false;
    };
    let frame = imm(first);
    if frame >= 0 || !is_addiu(first, 29, 29, frame) {
        return false;
    }
    let mut state = State {
        registers: [V::Unknown; 32],
        stack: BTreeMap::new(),
        null_checked: false,
        sentinel_registers: 0,
        unlinked_head: false,
        unlinked_inner: false,
        walked_to_sentinel: false,
    };
    state.registers[0] = V::Word(0);
    state.registers[4] = V::Thread;
    state.registers[29] = V::Stack(i32::from(frame));
    let mut index = 1;
    while let Some(&word) = words.get(index) {
        if is_jr_ra(word) {
            let Some(&slot) = words.get(index + 1) else {
                return false;
            };
            state.step(slot);
            return state.read(29) == V::Stack(0)
                && state.unlinked_head
                && state.unlinked_inner
                && state.walked_to_sentinel;
        }
        if jal_field(word).is_some() {
            let Some(&slot) = words.get(index + 1) else {
                return false;
            };
            state.step(slot);
            state.clobber_call();
            index += 2;
            continue;
        }
        state.step(word);
        index += 1;
    }
    false
}

pub fn guest_destroy_thread_present(words: &[u32]) -> bool {
    (0..words.len()).any(|index| {
        is_destroy_thread(&words[index..(index + DESTROY_THREAD_WORDS).min(words.len())])
    })
}
