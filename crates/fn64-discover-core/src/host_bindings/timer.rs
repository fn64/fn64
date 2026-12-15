//! `osSetTimer` recognizer.

use super::core::{imm, is_addiu, is_jr_ra, is_store_opcode, jal_field, op, rd, rs, rt};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const SET_TIMER_WORDS: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SetTimerValue {
    Unknown,
    /// Anything provably zero, used to clear the unlinked list pointers.
    Zero,
    /// The `OSTimer *`, o32 argument one.
    Timer,
    /// High and low words of the `countdown` argument. Under o32 the first
    /// 64-bit argument after the pointer is eight-byte aligned, so it occupies
    /// `$a2`/`$a3`... which is the *interval*; `countdown` therefore arrives in
    /// the caller's argument save area. See the offsets computed below.
    CountdownHigh,
    CountdownLow,
    /// High and low words of the `interval` argument, in `$a2`/`$a3`.
    IntervalHigh,
    IntervalLow,
    /// The destination `OSMesgQueue *`, from the argument save area.
    Queue,
    /// The `OSMesg`, from the argument save area.
    Mesg,
}

/// Recognize the public
/// `osSetTimer(OSTimer *, OSTime countdown, OSTime interval, OSMesgQueue *, OSMesg)`.
///
/// Every clause is a published-ABI property of the routine:
///
/// * it is a routine with a stack frame it restores before `jr $ra`;
/// * `$a0` is the `OSTimer *`, and `$a2`/`$a3` carry the 64-bit `interval`
///   (o32 eight-byte-aligns the first 64-bit argument after the pointer, so
///   `countdown` spills to the caller's argument save area at `frame + 16`,
///   with the queue and message following at `frame + 24` and `frame + 28`);
/// * the eight documented `OSTimer` words are written at their documented
///   offsets: `next`/`prev` cleared because the timer is not yet linked,
///   `value` from `countdown`, `interval` from `interval`, then `mq` and
///   `msg`; and
/// * an `interval` of zero makes the timer one-shot, so on that path `interval`
///   is also written from the `countdown` argument.
///
/// The stack-argument offsets are derived from the frame size rather than
/// pinned, so a build that inlines the timer-list walk and a build that
/// delegates it are both accepted despite their different frames. No register
/// assignment, instruction schedule or callee address is pinned.
pub(super) fn is_set_timer(words: &[u32]) -> bool {
    use SetTimerValue as V;

    const MIN_WORDS: usize = 12;
    if words.len() < MIN_WORDS || !is_addiu(words[0], 29, 29, imm(words[0])) || imm(words[0]) >= 0 {
        return false;
    }
    let frame_size = i32::from(imm(words[0])).unsigned_abs();
    let (Ok(countdown_high_slot), Ok(countdown_low_slot), Ok(queue_slot), Ok(mesg_slot)) = (
        i16::try_from(frame_size + 16),
        i16::try_from(frame_size + 20),
        i16::try_from(frame_size + 24),
        i16::try_from(frame_size + 28),
    ) else {
        return false;
    };

    let mut registers = [V::Unknown; 32];
    registers[0] = V::Zero;
    registers[4] = V::Timer;
    registers[6] = V::IntervalHigh;
    registers[7] = V::IntervalLow;
    let mut spill: BTreeMap<i16, V> = BTreeMap::new();
    // Every value observed written to each `OSTimer` word, across all paths.
    let mut fields: BTreeMap<i16, BTreeSet<V>> = BTreeMap::new();
    let mut saw_return = false;
    let mut frame_restored_at: Option<usize> = None;
    let mut post_init_call = false;

    let mut index = 1;
    while index < words.len() {
        let word = words[index];
        if is_jr_ra(word) {
            // Require a pre-return frame restore within 2 words of `jr $ra` so
            // a corrupted return cannot bleed across a following leaf function
            // (a 1-2 word leaf stub immediately after the restore still fits).
            saw_return = frame_restored_at.is_some_and(|at| index - at <= 2)
                || words
                    .get(index + 1)
                    .is_some_and(|&slot| is_addiu(slot, 29, 29, imm(words[0]).wrapping_neg()));
            break;
        }
        if is_addiu(word, 29, 29, imm(words[0]).wrapping_neg()) {
            frame_restored_at = Some(index);
            index += 1;
            continue;
        }
        if frame_restored_at.is_some() && rs(word) == 29 && matches!(op(word), 0x23 | 0x2b) {
            return false;
        }
        if jal_field(word).is_some() {
            if let Some(&slot) = words.get(index + 1) {
                set_timer_step(
                    &mut registers,
                    &mut spill,
                    &mut fields,
                    slot,
                    countdown_high_slot,
                    countdown_low_slot,
                    queue_slot,
                    mesg_slot,
                );
            }
            post_init_call |= registers[4] == V::Timer;
            for caller_saved in (1usize..16).chain([24usize, 25, 31]) {
                registers[caller_saved] = V::Unknown;
            }
            index += 2;
            continue;
        }
        set_timer_step(
            &mut registers,
            &mut spill,
            &mut fields,
            word,
            countdown_high_slot,
            countdown_low_slot,
            queue_slot,
            mesg_slot,
        );
        index += 1;
    }

    let wrote = |offset: i16, value: V| {
        fields
            .get(&offset)
            .is_some_and(|values| values.contains(&value))
    };

    saw_return
        && post_init_call
        // Not yet linked into the timer list.
        && wrote(0x00, V::Zero)
        && wrote(0x04, V::Zero)
        // value = countdown
        && wrote(0x08, V::CountdownHigh)
        && wrote(0x0c, V::CountdownLow)
        // interval = interval
        && wrote(0x10, V::IntervalHigh)
        && wrote(0x14, V::IntervalLow)
        // A zero interval means one-shot at countdown.
        && wrote(0x10, V::CountdownHigh)
        && wrote(0x14, V::CountdownLow)
        // Where the expiry message is delivered.
        && wrote(0x18, V::Queue)
        && wrote(0x1c, V::Mesg)
}

#[allow(clippy::too_many_arguments)]
fn set_timer_step(
    registers: &mut [SetTimerValue; 32],
    spill: &mut BTreeMap<i16, SetTimerValue>,
    fields: &mut BTreeMap<i16, BTreeSet<SetTimerValue>>,
    word: u32,
    countdown_high_slot: i16,
    countdown_low_slot: i16,
    queue_slot: i16,
    mesg_slot: i16,
) {
    use SetTimerValue as V;

    match op(word) {
        0x2b => {
            let source = registers[rt(word) as usize];
            if rs(word) == 29 {
                spill.insert(imm(word), source);
            } else if registers[rs(word) as usize] == V::Timer {
                fields.entry(imm(word)).or_default().insert(source);
            }
        }
        0x23 => {
            if rt(word) != 0 {
                registers[rt(word) as usize] = if rs(word) == 29 {
                    match imm(word) {
                        offset if offset == countdown_high_slot => V::CountdownHigh,
                        offset if offset == countdown_low_slot => V::CountdownLow,
                        offset if offset == queue_slot => V::Queue,
                        offset if offset == mesg_slot => V::Mesg,
                        offset => spill.get(&offset).copied().unwrap_or(V::Unknown),
                    }
                } else {
                    V::Unknown
                };
            }
        }
        0 => {
            let destination = rd(word) as usize;
            if destination == 0 {
                return;
            }
            match word & 0x3f {
                // Register moves propagate the tracked value.
                0x21 | 0x2d | 0x25 => {
                    registers[destination] = if rt(word) == 0 {
                        registers[rs(word) as usize]
                    } else if rs(word) == 0 {
                        registers[rt(word) as usize]
                    } else {
                        V::Unknown
                    };
                }
                0x08 | 0x09 => {}
                _ => registers[destination] = V::Unknown,
            }
        }
        // Branches and jumps write nothing we track.
        0x02..=0x07 | 0x14..=0x17 | 0x01 => {}
        _ => {
            if rt(word) != 0 && !is_store_opcode(op(word)) {
                registers[rt(word) as usize] = V::Unknown;
            }
        }
    }
}

/// `osStopTimer` recognizer window. The unoptimized compilation is 58 words.
pub(super) const STOP_TIMER_WORDS: usize = 80;
const STOP_TIMER_MAX_PATHS: usize = 64;

/// Provenance of an `OSTime` value word, as a set of the halves it sums.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TimeParts(u8);

impl TimeParts {
    const TIMER_LOW: Self = Self(1);
    const TIMER_HIGH: Self = Self(2);
    const NEXT_LOW: Self = Self(4);
    const NEXT_HIGH: Self = Self(8);
    /// The carry out of the low-word sum.
    const CARRY: Self = Self(16);
    const TIMER_DOUBLE: Self = Self(32);
    const NEXT_DOUBLE: Self = Self(64);

    const fn or(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const LOW_SUM: Self = Self::TIMER_LOW.or(Self::NEXT_LOW);
    const HIGH_SUM: Self = Self::TIMER_HIGH.or(Self::NEXT_HIGH).or(Self::CARRY);
    const DOUBLE_SUM: Self = Self::TIMER_DOUBLE.or(Self::NEXT_DOUBLE);

    const fn has_doubleword(self) -> bool {
        self.0 & Self::DOUBLE_SUM.0 != 0
    }

    const fn is_doubleword(self) -> bool {
        self.0 & !Self::DOUBLE_SUM.0 == 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopTimerValue {
    Unknown,
    Zero,
    MinusOne,
    /// The `OSTimer *`, o32 argument one.
    Timer,
    /// `t->next`, loaded from offset 0.
    Next,
    /// `t->prev`, loaded from offset 4.
    Prev,
    /// `&t->next->value`: the next timer's `OSTime` field at offset 16.
    NextValueField,
    /// A word or doubleword summed from `OSTime` halves.
    Time(TimeParts),
    /// The result of the first call: the interrupt mask the routine saves.
    SavedMask,
}

/// Recognize `osStopTimer(OSTimer *t)` as the guest compiles it.
///
/// The public manual declares the routine `void` and describes only the
/// stop. The clauses below are the compiled routine's observable shape,
/// first read from the disassembly of the #372 title's guest copy, and the
/// `OSTimer` layout (`next` 0, `prev` 4, `value` 16). Every feasible forward
/// path from the entry to the first `jr $ra` is followed separately, and each
/// one must be one of two kinds:
///
/// * **inactive**: it takes the `t->next == NULL` side of the null test, calls
///   nothing, stores nothing outside its frame, and returns `-1`;
/// * **active**: it takes the linked side, masks interrupts (the first call's
///   result is passed back to a later call), does the unlink
///   `t->prev->next = t->next`, `t->next->prev = t->prev` and clears both
///   links with word stores while masked, and returns `0` after the mask is
///   restored.
///
/// Every path returns with `$sp` at its entry value, moving it only by
/// `addiu $sp, $sp, imm`. Both kinds must occur, and at least one active path
/// adds the stopped timer's remaining `value` into its successor's while
/// masked: the low words summed with `addu` and stored, the carry out of that
/// sum added with both high words and stored, or one `daddu` doubleword sum.
/// The routine has no loops, no indirect or coprocessor branches, no `eret`,
/// `syscall`, `break` or trap, and no second return, so a path that needs one
/// is not this routine, and every word that supports the match lies inside
/// the span the first return closes. A branch whose operands are constants on
/// its path follows only the side it takes.
///
/// No register assignment, schedule, callee address or global is pinned;
/// argument spills are followed through the frame at the width they were
/// stored, and any store overlapping a slot forgets it.
pub(super) fn is_stop_timer(words: &[u32]) -> bool {
    is_stop_timer_within(words, STOP_TIMER_MAX_PATHS)
}

pub(super) fn is_stop_timer_within(words: &[u32], max_paths: usize) -> bool {
    const MIN_WORDS: usize = 16;
    if words.len() < MIN_WORDS || !is_addiu(words[0], 29, 29, imm(words[0])) || imm(words[0]) >= 0 {
        return false;
    }
    let frame = imm(words[0]).wrapping_neg();
    let Some(ret) = words.iter().position(|&word| is_jr_ra(word)) else {
        return false;
    };
    if ret + 1 >= words.len() {
        return false;
    }
    let Some(paths) = stop_timer_paths(&words[..ret + 2], ret, frame, max_paths) else {
        return false;
    };

    let mut inactive = false;
    let mut active = false;
    let mut carried = false;
    for path in &paths {
        if path.sp != 0 || path.facts.stack_unsupported {
            return false;
        }
        match path.side {
            Some(NullSide::Inactive)
                if path.calls == 0
                    && !path.facts.stored_outside_frame
                    && path.registers[2] == StopTimerValue::MinusOne =>
            {
                inactive = true;
            }
            Some(NullSide::Linked)
                if path.calls >= 2
                    && path.facts.unlinked()
                    && path.registers[2] == StopTimerValue::Zero =>
            {
                active = true;
                carried |= path.facts.carried_value();
            }
            _ => return false,
        }
    }
    inactive && active && carried
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NullSide {
    Inactive,
    Linked,
}

#[derive(Clone)]
struct StopTimerPath {
    frame: i32,
    /// `$sp` minus its value at entry.
    sp: i32,
    registers: [StopTimerValue; 32],
    /// Frame slots by entry-relative address: the value and the store width.
    spill: BTreeMap<i32, (StopTimerValue, i32)>,
    facts: StopTimerFacts,
    calls: usize,
    side: Option<NullSide>,
}

impl StopTimerPath {
    fn masked(&self) -> bool {
        self.calls > 0 && !self.facts.mask_restored
    }

    fn step(&mut self, word: u32) {
        let masked = self.masked();
        stop_timer_step(self, masked, word);
    }

    fn call(&mut self, delay_slot: u32) {
        use StopTimerValue as V;
        self.step(delay_slot);
        if self.calls > 0 && self.registers[4] == V::SavedMask {
            self.facts.mask_restored = true;
        }
        for caller_saved in (1usize..16).chain([24usize, 25, 31]) {
            self.registers[caller_saved] = V::Unknown;
        }
        if self.calls == 0 {
            self.registers[2] = V::SavedMask;
        }
        self.calls += 1;
    }
}

/// Branches, jumps, coprocessor branches, `eret`, and the instructions that
/// can raise an exception on purpose (`syscall`, `break`, traps).
fn is_control_transfer(word: u32) -> bool {
    const ERET: u32 = 0x4200_0018;
    jal_field(word).is_some()
        || matches!(op(word), 0x01 | 0x02 | 0x04..=0x07 | 0x14..=0x17)
        || (op(word) == 0 && matches!(word & 0x3f, 0x08 | 0x09 | 0x0c | 0x0d | 0x30..=0x34 | 0x36))
        || (matches!(op(word), 0x10..=0x13) && rs(word) == 8)
        || word == ERET
}

/// The general register `word` writes, for the stack-pointer check.
fn written_register(word: u32) -> Option<u32> {
    match op(word) {
        0x00 => Some(rd(word)),
        0x01 if rt(word) & 0x10 != 0 => Some(31),
        0x03 => Some(31),
        0x08..=0x0f | 0x18..=0x1b | 0x20..=0x27 | 0x30 | 0x34 | 0x37 | 0x38 | 0x3c => {
            Some(rt(word))
        }
        0x10..=0x12 if rs(word) <= 2 => Some(rt(word)),
        _ => None,
    }
}

/// The outcome of a branch whose operands are constants on this path, or
/// whose two operands are the same register.
fn constant_branch_outcome(registers: &[StopTimerValue; 32], word: u32) -> Option<bool> {
    use StopTimerValue as V;
    let constant = |register: u32| match (register, registers[register as usize]) {
        (0, _) | (_, V::Zero) => Some(0i64),
        (_, V::MinusOne) => Some(-1),
        _ => None,
    };
    let same = rs(word) == rt(word);
    let a = constant(rs(word));
    let b = constant(rt(word));
    match op(word) {
        0x04 | 0x14 if same => Some(true),
        0x05 | 0x15 if same => Some(false),
        0x04 | 0x14 => Some(a? == b?),
        0x05 | 0x15 => Some(a? != b?),
        0x06 | 0x16 => Some(a? <= 0),
        0x07 | 0x17 => Some(a? > 0),
        0x01 => match rt(word) {
            0x00 | 0x02 => Some(a? < 0),
            0x01 | 0x03 => Some(a? >= 0),
            _ => None,
        },
        _ => None,
    }
}

/// Every feasible forward path from the entry to the return at `ret`, or
/// `None` when a path needs a construct this routine does not have or there
/// are more than `max_paths` of them.
fn stop_timer_paths(
    body: &[u32],
    ret: usize,
    frame: i16,
    max_paths: usize,
) -> Option<Vec<StopTimerPath>> {
    use StopTimerValue as V;

    let mut registers = [V::Unknown; 32];
    registers[0] = V::Zero;
    registers[4] = V::Timer;
    let entry = StopTimerPath {
        frame: i32::from(frame),
        sp: -i32::from(frame),
        registers,
        spill: BTreeMap::new(),
        facts: StopTimerFacts::default(),
        calls: 0,
        side: None,
    };
    let delay_slot = |index: usize| {
        body.get(index)
            .copied()
            .filter(|&w| !is_control_transfer(w))
    };
    let mut pending = vec![(1usize, entry)];
    let mut finished: Vec<StopTimerPath> = Vec::new();
    while let Some((mut index, mut path)) = pending.pop() {
        loop {
            let word = *body.get(index)?;
            if index == ret {
                path.step(delay_slot(ret + 1)?);
                finished.push(path);
                break;
            }
            if jal_field(word).is_some() {
                path.call(delay_slot(index + 1)?);
                index += 2;
                continue;
            }
            if !is_control_transfer(word) {
                path.step(word);
                index += 1;
                continue;
            }
            let regimm = op(word) == 1;
            let conditional = matches!(op(word), 0x04..=0x07 | 0x14..=0x17)
                || (regimm && matches!(rt(word), 0x00..=0x03));
            if !conditional {
                return None;
            }
            let target = index as isize + 1 + isize::from(imm(word));
            if target <= index as isize + 1 || target as usize > ret {
                return None;
            }
            let target = target as usize;
            let slot = delay_slot(index + 1)?;
            let likely = matches!(op(word), 0x14..=0x17) || (regimm && rt(word) >= 2);
            match constant_branch_outcome(&path.registers, word) {
                Some(true) => {
                    path.step(slot);
                    index = target;
                    continue;
                }
                Some(false) => {
                    if !likely {
                        path.step(slot);
                    }
                    index += 2;
                    continue;
                }
                None => {}
            }
            let side = (path.calls == 0
                && path.side.is_none()
                && is_null_test_of_next(&path.registers, word))
            .then(|| matches!(op(word), 0x04 | 0x14));
            let mut taken = path.clone();
            taken.step(slot);
            if !likely {
                path.step(slot);
            }
            if let Some(taken_is_null) = side {
                let (taken_side, fall_side) = if taken_is_null {
                    (NullSide::Inactive, NullSide::Linked)
                } else {
                    (NullSide::Linked, NullSide::Inactive)
                };
                taken.side = Some(taken_side);
                path.side = Some(fall_side);
            }
            pending.push((target, taken));
            if pending.len() + finished.len() + 1 > max_paths {
                return None;
            }
            index += 2;
        }
    }
    Some(finished)
}

fn is_null_test_of_next(registers: &[StopTimerValue; 32], word: u32) -> bool {
    use StopTimerValue as V;
    matches!(op(word), 0x04 | 0x05 | 0x14 | 0x15)
        && matches!(
            (registers[rs(word) as usize], registers[rt(word) as usize]),
            (V::Next, V::Zero) | (V::Zero, V::Next)
        )
}

#[derive(Clone, Default)]
struct StopTimerFacts {
    mask_restored: bool,
    /// `$sp` was written other than by `addiu $sp, $sp, imm`, or rose above
    /// its entry value.
    stack_unsupported: bool,
    stored_outside_frame: bool,
    carried_low: bool,
    carried_high: bool,
    carried_doubleword: bool,
    prev_next_linked: bool,
    next_prev_linked: bool,
    cleared_next: bool,
    cleared_prev: bool,
}

impl StopTimerFacts {
    fn unlinked(&self) -> bool {
        self.mask_restored
            && self.prev_next_linked
            && self.next_prev_linked
            && self.cleared_next
            && self.cleared_prev
    }

    fn carried_value(&self) -> bool {
        self.carried_doubleword || (self.carried_low && self.carried_high)
    }
}

fn stop_timer_step(path: &mut StopTimerPath, masked: bool, word: u32) {
    use StopTimerValue as V;
    use TimeParts as T;

    let registers = &mut path.registers;
    let facts = &mut path.facts;
    let base = registers[rs(word) as usize];
    let source = registers[rt(word) as usize];
    let set = |registers: &mut [V; 32], register: u32, value: V| {
        if register != 0 {
            registers[register as usize] = value;
        }
    };
    if is_addiu(word, 29, 29, imm(word)) {
        path.sp += i32::from(imm(word));
        if path.sp > 0 {
            facts.stack_unsupported = true;
        }
        return;
    }
    if written_register(word) == Some(29) {
        facts.stack_unsupported = true;
    }
    let stack_address = path.sp + i32::from(imm(word));
    if is_store_opcode(op(word)) {
        // swl/swr/sdl/sdr may touch any byte of the aligned doubleword.
        let (start, end) = match op(word) {
            0x28 => (stack_address, stack_address + 1),
            0x29 => (stack_address, stack_address + 2),
            0x2a | 0x2c..=0x2e => (stack_address - 7, stack_address + 8),
            0x3c..=0x3f => (stack_address, stack_address + 8),
            _ => (stack_address, stack_address + 4),
        };
        // The frame and the caller's sixteen-byte argument save area.
        let in_frame = rs(word) == 29 && start >= -path.frame && end <= 16;
        if !in_frame {
            facts.stored_outside_frame = true;
        }
        if rs(word) == 29 {
            path.spill
                .retain(|&slot, &mut (_, width)| slot + width <= start || slot >= end);
        }
    }
    let word_store = op(word) == 0x2b;
    match op(word) {
        // sw / sd
        0x2b | 0x3f => match (rs(word), base, imm(word), source) {
            (29, ..) => {
                // A word spill keeps only the low word.
                let slot = match source {
                    V::Time(parts) if word_store && parts.has_doubleword() => (V::Unknown, 4),
                    _ if word_store => (source, 4),
                    _ => (source, 8),
                };
                path.spill.insert(stack_address, slot);
            }
            _ if !masked => {}
            (_, V::Timer, 0, V::Zero) if word_store => facts.cleared_next = true,
            (_, V::Timer, 4, V::Zero) if word_store => facts.cleared_prev = true,
            (_, V::Prev, 0, V::Next) if word_store => facts.prev_next_linked = true,
            (_, V::Next, 4, V::Prev) if word_store => facts.next_prev_linked = true,
            (_, V::Next, 16, V::Time(parts)) | (_, V::NextValueField, 0, V::Time(parts)) => {
                if word_store && parts == T::HIGH_SUM {
                    facts.carried_high = true;
                } else if !word_store && parts == T::DOUBLE_SUM {
                    facts.carried_doubleword = true;
                }
            }
            (_, V::Next, 20, V::Time(T::LOW_SUM))
            | (_, V::NextValueField, 4, V::Time(T::LOW_SUM))
                if word_store =>
            {
                facts.carried_low = true;
            }
            _ => {}
        },
        // lw / ld
        0x23 | 0x37 => {
            let word_load = op(word) == 0x23;
            let value = match (rs(word), base, imm(word), word_load) {
                (29, ..) => match path.spill.get(&stack_address) {
                    Some(&(value, 4)) if word_load => value,
                    Some(&(value, 8)) if !word_load => value,
                    _ => V::Unknown,
                },
                (_, V::Timer, 0, true) => V::Next,
                (_, V::Timer, 4, true) => V::Prev,
                (_, V::Timer, 16, true) => V::Time(T::TIMER_HIGH),
                (_, V::Timer, 20, true) => V::Time(T::TIMER_LOW),
                (_, V::Timer, 16, false) => V::Time(T::TIMER_DOUBLE),
                (_, V::Next, 16, true) | (_, V::NextValueField, 0, true) => V::Time(T::NEXT_HIGH),
                (_, V::Next, 20, true) | (_, V::NextValueField, 4, true) => V::Time(T::NEXT_LOW),
                (_, V::Next, 16, false) | (_, V::NextValueField, 0, false) => {
                    V::Time(T::NEXT_DOUBLE)
                }
                _ => V::Unknown,
            };
            set(registers, rt(word), value);
        }
        // addiu / daddiu
        0x09 | 0x19 => {
            let value = match (rs(word), base, imm(word)) {
                (0, _, 0) => V::Zero,
                (0, _, -1) => V::MinusOne,
                // addiu keeps only the low word.
                (_, V::Time(parts), 0) if op(word) == 0x09 && parts.has_doubleword() => V::Unknown,
                (_, _, 0) => base,
                (_, V::Next, 16) => V::NextValueField,
                _ => V::Unknown,
            };
            set(registers, rt(word), value);
        }
        0 => {
            let truncated = |value: V| match value {
                V::Time(parts) if parts.has_doubleword() => V::Unknown,
                value => value,
            };
            let value = match (word & 0x3f, base, source) {
                // Moves; addu keeps only the low word.
                (0x2d | 0x25, _, _) if rt(word) == 0 => base,
                (0x2d | 0x25, _, _) if rs(word) == 0 => source,
                (0x21, _, _) if rt(word) == 0 => truncated(base),
                (0x21, _, _) if rs(word) == 0 => truncated(source),
                // addu sums disjoint words, daddu disjoint doublewords.
                (0x21, V::Time(a), V::Time(b))
                    if a.0 & b.0 == 0 && !a.has_doubleword() && !b.has_doubleword() =>
                {
                    V::Time(a.or(b))
                }
                (0x2d, V::Time(a), V::Time(b))
                    if a.0 & b.0 == 0 && a.is_doubleword() && b.is_doubleword() =>
                {
                    V::Time(a.or(b))
                }
                // sltu: the carry out of the low sum, compared with one addend.
                (0x2b, V::Time(T::LOW_SUM), V::Time(T::TIMER_LOW | T::NEXT_LOW)) => {
                    V::Time(T::CARRY)
                }
                _ => V::Unknown,
            };
            set(registers, rd(word), value);
        }
        _ => {
            if !is_store_opcode(op(word)) {
                set(registers, rt(word), V::Unknown);
            }
        }
    }
}
