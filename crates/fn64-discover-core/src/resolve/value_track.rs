use super::*;
use std::cmp::Ordering;
use std::sync::Arc;

/// A sorted, deduplicated value set that keeps the zero- and one-element cases
/// allocation-free: `Empty` and `One` never touch the heap, and `Many` stores
/// the sorted run behind an `Arc`, so cloning a shared set is a refcount bump.
///
/// Invariant: the element run is sorted with no duplicates, and the variant
/// encodes the length -- `Empty` iff empty, `One` iff exactly one, `Many` iff
/// two or more. Under that invariant equality and ordering are exactly
/// `BTreeSet`'s (lexicographic over the sorted elements), so swapping one in
/// cannot change any derived comparison or iteration order.
#[derive(Debug, Clone)]
pub(super) enum SmallSortedSet<T> {
    Empty,
    One(T),
    Many(Arc<[T]>),
}

impl<T> SmallSortedSet<T> {
    fn as_slice(&self) -> &[T] {
        match self {
            Self::Empty => &[],
            Self::One(value) => std::slice::from_ref(value),
            Self::Many(slice) => slice,
        }
    }

    fn len(&self) -> usize {
        self.as_slice().len()
    }

    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    pub(super) fn iter(&self) -> std::slice::Iter<'_, T> {
        self.as_slice().iter()
    }

    fn first(&self) -> Option<&T> {
        self.as_slice().first()
    }

    /// The sole element, when the set holds exactly one.
    fn single(&self) -> Option<&T> {
        match self {
            Self::One(value) => Some(value),
            _ => None,
        }
    }

    fn from_one(value: T) -> Self {
        Self::One(value)
    }

    /// Wrap an already sorted, deduplicated run; the variant must match the
    /// length (enforced by every caller path).
    fn from_sorted_vec(mut values: Vec<T>) -> Self {
        match values.len() {
            0 => Self::Empty,
            1 => Self::One(values.pop().unwrap()),
            _ => Self::Many(Arc::from(values)),
        }
    }

    fn clear(&mut self) {
        *self = Self::Empty;
    }
}

impl<T: Copy + Ord> SmallSortedSet<T> {
    fn from_iter_bounded<I: IntoIterator<Item = T>>(iter: I, max_len: usize) -> Option<Self> {
        let mut values: Vec<T> = iter.into_iter().collect();
        values.sort_unstable();
        values.dedup();
        if values.len() > max_len {
            return None;
        }
        Some(Self::from_sorted_vec(values))
    }

    fn from_iter_unbounded<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self::from_iter_bounded(iter, usize::MAX)
            .expect("unbounded construction never exceeds its bound")
    }

    /// Sorted two-pointer union, `None` when the merged run exceeds
    /// `max_len`. Fast-paths the empty, equal, and singleton cases without
    /// allocating a scratch `Vec`.
    fn union_bounded(&self, other: &Self, max_len: usize) -> Option<Self> {
        match (self, other) {
            (Self::Empty, _) => return (other.len() <= max_len).then(|| Self::clone(other)),
            (_, Self::Empty) => return (self.len() <= max_len).then(|| Self::clone(self)),
            _ if self == other => return (self.len() <= max_len).then(|| Self::clone(self)),
            (Self::One(left), Self::One(right)) => {
                if max_len < 2 {
                    return None;
                }
                let (lower, higher) = if left <= right {
                    (*left, *right)
                } else {
                    (*right, *left)
                };
                return Some(Self::Many(Arc::from(vec![lower, higher])));
            }
            _ => {}
        }
        let (left, right) = (self.as_slice(), other.as_slice());
        let mut merged = Vec::with_capacity(left.len() + right.len());
        let (mut li, mut ri) = (0, 0);
        while li < left.len() && ri < right.len() {
            match left[li].cmp(&right[ri]) {
                Ordering::Less => {
                    merged.push(left[li]);
                    li += 1;
                }
                Ordering::Greater => {
                    merged.push(right[ri]);
                    ri += 1;
                }
                Ordering::Equal => {
                    merged.push(left[li]);
                    li += 1;
                    ri += 1;
                }
            }
        }
        merged.extend_from_slice(&left[li..]);
        merged.extend_from_slice(&right[ri..]);
        if merged.len() > max_len {
            return None;
        }
        Some(Self::from_sorted_vec(merged))
    }

    fn union(&self, other: &Self) -> Self {
        self.union_bounded(other, usize::MAX)
            .expect("unbounded union never exceeds its bound")
    }

    /// Sorted two-pointer intersection of two sets that both satisfy the
    /// sorted-deduplicated invariant.
    fn intersect_sorted(&self, other: &Self) -> Self {
        if self.is_empty() || other.is_empty() {
            return Self::Empty;
        }
        let (left, right) = (self.as_slice(), other.as_slice());
        let mut merged = Vec::new();
        let (mut li, mut ri) = (0, 0);
        while li < left.len() && ri < right.len() {
            match left[li].cmp(&right[ri]) {
                Ordering::Less => li += 1,
                Ordering::Greater => ri += 1,
                Ordering::Equal => {
                    merged.push(left[li]);
                    li += 1;
                    ri += 1;
                }
            }
        }
        Self::from_sorted_vec(merged)
    }

    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        let other = Self::from_iter_unbounded(iter);
        let joined = self.union(&other);
        *self = joined;
    }
}

impl<T: PartialEq> PartialEq for SmallSortedSet<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Many(left), Self::Many(right)) if Arc::ptr_eq(left, right) => true,
            _ => self.as_slice() == other.as_slice(),
        }
    }
}

impl<T: PartialEq> Eq for SmallSortedSet<T> {}

impl<T: Ord> PartialOrd for SmallSortedSet<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: Ord> Ord for SmallSortedSet<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_slice().cmp(other.as_slice())
    }
}

/// Set GPR `i`, keeping `$zero` pinned to 0 (a write to `$zero` is discarded
/// by hardware).
pub(super) fn set(reg: &mut [Option<u32>; 32], i: u8, v: Option<u32>) {
    if i != 0 {
        reg[i as usize] = v;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum AbstractValue {
    Unknown,
    Concrete(SmallSortedSet<u32>),
    Stack { root: u32, offsets: SmallSortedSet<i32> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompareBoundKind {
    UnsignedLt,
    UnsignedGtConst,
    SignedLt,
    SignedGtConst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CompareBound {
    pub(super) index_reg: u8,
    pub(super) upper: u32,
    pub(super) kind: CompareBoundKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TrackedValue {
    value: AbstractValue,
    known_zero: u32,
    known_one: u32,
    memory_sources: SmallSortedSet<u32>,
    /// A singleton load-image word copied without arithmetic transformation.
    /// This is deliberately distinct from `memory_sources`: the latter is
    /// data-flow provenance and survives arithmetic for indirect-resolution
    /// diagnostics, while this identity proof must be cleared by arithmetic.
    unchanged_static_word_source: Option<u32>,
    bounded_index: bool,
    /// True only when this value was loaded via `load_word` from a
    /// non-static-memory `bounded_index` address across multiple static table
    /// slots (preserved only across constant/PIC offset arithmetic). Distinguishes
    /// real jump-table loads from arbitrary arithmetic combining unrelated static
    /// loads with a bounded mask.
    from_bounded_table_load: bool,
    through_memory: bool,
    from_static_memory: bool,
    /// True when MIPS-III 64-bit GPR bits `63..=32` are proven zero, so the
    /// tracked 32-bit value equals the full 64-bit unsigned GPR value.
    upper32_zero: bool,
    /// True when MIPS-III 64-bit GPR bits `63..=32` are proven equal to the
    /// sign-extension of bit 31 (`i64::from(low32 as i32) as u64`), as produced
    /// by canonical 32-bit MIPS instructions (`lui`, `addiu`, `addu`, `lw`, etc.).
    sign_ext32: bool,
    /// True when MIPS-III 64-bit GPR bit 63 is proven zero (`(gpr as i64) >= 0`).
    /// Strictly implied by `upper32_zero` and also established by zero-compare
    /// branches (`bltz`/`bgez`/`blez`/`bgtz`).
    nonneg_64: bool,
    /// True when every represented 64-bit GPR value satisfies
    /// `(gpr == 0) <=> ((gpr as u32) == 0)` — i.e., every value is either
    /// 32-bit zero-extended (`upper32 == 0`) or 32-bit sign-extended
    /// (`upper32 == sign_ext32(low32)`). Required before a 64-bit branch
    /// against `$zero` (`beq`/`bne`/`beql`/`bnel`) may prune or prove
    /// infeasibility on the tracked 32-bit value set.
    zero_equiv_32: bool,
    /// When this value is the 0/1 result of a bounded integer compare against
    /// `index_reg`, records the bound a dominating `beq`/`bne`/`beql`/`bnel`
    /// against `$zero` proves on its guarded edge, even across a block
    /// boundary. Cleared the instant `index_reg` is rewritten (see
    /// `set_register`) and stripped on memory spills (`store_word`), so the tag
    /// can never refer to a stale index.
    compare_bound: Option<CompareBound>,
}

impl TrackedValue {
    pub(super) const fn unknown() -> Self {
        Self {
            value: AbstractValue::Unknown,
            known_zero: 0,
            known_one: 0,
            memory_sources: SmallSortedSet::Empty,
            unchanged_static_word_source: None,
            bounded_index: false,
            from_bounded_table_load: false,
            through_memory: false,
            from_static_memory: false,
            upper32_zero: false,
            sign_ext32: false,
            nonneg_64: false,
            zero_equiv_32: false,
            compare_bound: None,
        }
    }

    #[inline(always)]
    fn is_plain_unknown(&self) -> bool {
        matches!(self.value, AbstractValue::Unknown)
            && self.known_zero == 0
            && self.known_one == 0
            && self.memory_sources.is_empty()
            && self.unchanged_static_word_source.is_none()
            && !self.bounded_index
            && !self.from_bounded_table_load
            && !self.through_memory
            && !self.from_static_memory
            && !self.upper32_zero
            && !self.sign_ext32
            && !self.nonneg_64
            && !self.zero_equiv_32
            && self.compare_bound.is_none()
    }

    /// The 0/1 abstract result of an integer compare (`sltiu`/`sltu`/`slti`/`slt`).
    /// Carries `known_zero = 0xffff_fffe`, `upper32_zero = true`, `nonneg_64 = true`,
    /// and an optional `CompareBound` consumed by a dominating branch against `$zero`.
    fn compare_flag(compare_bound: Option<CompareBound>) -> Self {
        Self {
            value: AbstractValue::Unknown,
            known_zero: 0xffff_fffe,
            known_one: 0,
            memory_sources: SmallSortedSet::Empty,
            unchanged_static_word_source: None,
            bounded_index: false,
            from_bounded_table_load: false,
            through_memory: false,
            from_static_memory: false,
            upper32_zero: true,
            sign_ext32: true,
            nonneg_64: true,
            zero_equiv_32: true,
            compare_bound,
        }
    }

    /// Apply 32-bit sign-extension to bits `63..=32` (MIPS-III 32-bit ALU/load
    /// semantics): upper 32 bits are zero iff bit 31 is proven zero and the
    /// value is not a mutable static-memory initial word.
    fn with_sign_ext32_width(mut self) -> Self {
        let bit31_zero = !self.from_static_memory && (self.known_zero & 0x8000_0000) != 0;
        self.upper32_zero = bit31_zero;
        self.sign_ext32 = !self.from_static_memory;
        self.nonneg_64 = bit31_zero;
        self.zero_equiv_32 = true;
        self
    }

    /// Apply 32-bit zero-extension to bits `63..=32` (MIPS-III `lbu`/`lhu`/
    /// `lwu`/`andi`/`srl > 0`/`slt*` semantics).
    fn with_zero_ext32_width(mut self) -> Self {
        let bit31_zero = !self.from_static_memory && (self.known_zero & 0x8000_0000) != 0;
        self.upper32_zero = true;
        self.sign_ext32 = bit31_zero;
        self.nonneg_64 = true;
        self.zero_equiv_32 = true;
        self
    }

    /// Exact full 64-bit VR4300 GPR representation of a tracked 32-bit value
    /// when upper 32 bits are proven zero-extended or sign-extended.
    fn exact_u64_of(&self, low32: u32) -> Option<u64> {
        if self.from_static_memory {
            return None;
        }
        if self.upper32_zero {
            Some(u64::from(low32))
        } else if self.sign_ext32 {
            Some(i64::from(low32 as i32) as u64)
        } else {
            None
        }
    }

    fn is_exact_zero_64(&self) -> bool {
        self.upper32_zero && self.non_static_singleton() == Some(0)
    }

    fn non_static_singleton(&self) -> Option<u32> {
        (!self.from_static_memory)
            .then(|| self.concrete_values()?.single().copied())
            .flatten()
    }

    /// A non-static concrete singleton whose upper 32 GPR bits are proven zero,
    /// so its full 64-bit unsigned value equals `u64::from(c)`.
    fn non_static_u32_singleton(&self) -> Option<u32> {
        (self.upper32_zero)
            .then(|| self.non_static_singleton())
            .flatten()
    }

    fn constant(value: u32) -> Self {
        Self::concrete_set(SmallSortedSet::from_one(value))
    }

    fn concrete(values: impl IntoIterator<Item = u32>) -> Self {
        match SmallSortedSet::from_iter_bounded(values, MAX_VALUE_SET) {
            Some(values) => Self::concrete_set(values),
            None => Self::unknown(),
        }
    }

    /// Build from an already sorted, deduplicated, bounded set.
    fn concrete_set(values: SmallSortedSet<u32>) -> Self {
        if values.is_empty() || values.len() > MAX_VALUE_SET {
            return Self::unknown();
        }
        let known_one = values
            .iter()
            .copied()
            .reduce(|left, right| left & right)
            .unwrap();
        let known_zero = values
            .iter()
            .copied()
            .map(|value| !value)
            .reduce(|left, right| left & right)
            .unwrap();
        Self {
            value: AbstractValue::Concrete(values),
            known_zero,
            known_one,
            memory_sources: SmallSortedSet::Empty,
            unchanged_static_word_source: None,
            bounded_index: false,
            from_bounded_table_load: false,
            through_memory: false,
            from_static_memory: false,
            upper32_zero: false,
            sign_ext32: false,
            nonneg_64: false,
            zero_equiv_32: false,
            compare_bound: None,
        }
    }

    fn stack(root: u32, offset: i32) -> Self {
        Self {
            value: AbstractValue::Stack {
                root,
                offsets: SmallSortedSet::from_one(offset),
            },
            known_zero: 0,
            known_one: 0,
            memory_sources: SmallSortedSet::Empty,
            unchanged_static_word_source: None,
            bounded_index: false,
            from_bounded_table_load: false,
            through_memory: false,
            from_static_memory: false,
            upper32_zero: false,
            sign_ext32: false,
            nonneg_64: false,
            zero_equiv_32: false,
            compare_bound: None,
        }
    }

    fn join(&self, other: &Self) -> Self {
        // An equal, non-unknown value joins to itself: every field below is
        // idempotent on equal inputs, and the unknown-value flag reset below
        // cannot apply. The clone is cheap -- `Many` sets are `Arc` refcount
        // bumps. An `Unknown` value carrying provenance flags must fall
        // through so the reset still clears them.
        if self == other && !matches!(self.value, AbstractValue::Unknown) {
            return self.clone();
        }
        let value = match (&self.value, &other.value) {
            (AbstractValue::Concrete(left), AbstractValue::Concrete(right)) => {
                match left.union_bounded(right, MAX_VALUE_SET) {
                    Some(union) => AbstractValue::Concrete(union),
                    None => AbstractValue::Unknown,
                }
            }
            (
                AbstractValue::Stack {
                    root: left_root,
                    offsets: left,
                },
                AbstractValue::Stack {
                    root: right_root,
                    offsets: right,
                },
            ) if left_root == right_root => {
                match left.union_bounded(right, MAX_VALUE_SET) {
                    Some(union) => AbstractValue::Stack {
                        root: *left_root,
                        offsets: union,
                    },
                    None => AbstractValue::Unknown,
                }
            }
            _ => AbstractValue::Unknown,
        };
        let mut joined = Self {
            value,
            known_zero: self.known_zero & other.known_zero,
            known_one: self.known_one & other.known_one,
            memory_sources: self.memory_sources.union(&other.memory_sources),
            unchanged_static_word_source: if self.unchanged_static_word_source
                == other.unchanged_static_word_source
            {
                self.unchanged_static_word_source
            } else {
                None
            },
            bounded_index: self.bounded_index && other.bounded_index,
            from_bounded_table_load: self.from_bounded_table_load && other.from_bounded_table_load,
            through_memory: self.through_memory || other.through_memory,
            from_static_memory: self.from_static_memory || other.from_static_memory,
            upper32_zero: self.upper32_zero && other.upper32_zero,
            sign_ext32: self.sign_ext32 && other.sign_ext32,
            nonneg_64: self.nonneg_64 && other.nonneg_64,
            zero_equiv_32: self.zero_equiv_32 && other.zero_equiv_32,
            // A joined value keeps its compare bound only when both sides agree
            // on the exact CompareBound.
            compare_bound: if self.compare_bound == other.compare_bound {
                self.compare_bound
            } else {
                None
            },
        };
        if matches!(joined.value, AbstractValue::Unknown) {
            joined.memory_sources.clear();
            joined.unchanged_static_word_source = None;
            joined.bounded_index = false;
            joined.from_bounded_table_load = false;
            joined.through_memory = false;
            joined.from_static_memory = false;
        }
        joined
    }

    /// Join `other` into `self` in place, returning whether `self` changed.
    ///
    /// Fast-paths the two dominant CFG-merge cases without allocating or
    /// cloning: a plain `Unknown` is an absorbing top element (joining anything
    /// into it is a no-op), and an equal non-unknown value is idempotent.
    #[inline]
    fn join_in_place(&mut self, other: &Self) -> bool {
        if self.is_plain_unknown() {
            return false;
        }
        if !matches!(self.value, AbstractValue::Unknown) && self == other {
            return false;
        }
        let joined = self.join(other);
        if *self == joined {
            return false;
        }
        *self = joined;
        true
    }

    fn concrete_values(&self) -> Option<&SmallSortedSet<u32>> {
        match &self.value {
            AbstractValue::Concrete(values) => Some(values),
            _ => None,
        }
    }

    fn map_concrete(&self, op: impl Fn(u32) -> u32) -> Self {
        let Some(values) = self.concrete_values() else {
            return Self::unknown();
        };
        let mut result = Self::concrete(values.iter().copied().map(op));
        if self.from_static_memory {
            result.known_zero = 0;
            result.known_one = 0;
        }
        result.memory_sources = self.memory_sources.clone();
        result.unchanged_static_word_source = None;
        result.bounded_index = !self.from_static_memory && self.bounded_index;
        result.from_bounded_table_load = false;
        result.through_memory = self.through_memory;
        result.from_static_memory = self.from_static_memory;
        result
    }

    fn known_zero(mask: u32) -> Self {
        let mut value = Self::unknown();
        value.known_zero = mask;
        value
    }

    fn bitwise(
        &self,
        other: &Self,
        op: impl Fn(u32, u32) -> u32,
        known_zero: u32,
        known_one: u32,
        upper32_zero: bool,
        sign_ext32: bool,
        nonneg_64: bool,
        zero_equiv_32: bool,
    ) -> Self {
        let mut result = self.binary(other, op);
        let from_static_memory = self.from_static_memory || other.from_static_memory;
        result.known_zero = known_zero;
        result.known_one = known_one;
        result.memory_sources = self.memory_sources.union(&other.memory_sources);
        result.unchanged_static_word_source = None;
        result.bounded_index = !from_static_memory && (self.bounded_index || other.bounded_index);
        result.from_bounded_table_load = false;
        result.through_memory = self.through_memory || other.through_memory;
        result.from_static_memory = from_static_memory;
        result.upper32_zero = upper32_zero;
        result.sign_ext32 = !from_static_memory
            && (sign_ext32 || (upper32_zero && (known_zero & 0x8000_0000) != 0));
        result.nonneg_64 = nonneg_64;
        result.zero_equiv_32 = zero_equiv_32;
        result
    }

    fn bitand(&self, other: &Self) -> Self {
        let upper32_zero = self.upper32_zero || other.upper32_zero;
        self.bitwise(
            other,
            |left, right| left & right,
            self.known_zero | other.known_zero,
            self.known_one & other.known_one,
            upper32_zero,
            self.sign_ext32 && other.sign_ext32,
            self.nonneg_64 || other.nonneg_64,
            upper32_zero,
        )
    }

    fn bitor(&self, other: &Self) -> Self {
        let upper32_zero = self.upper32_zero && other.upper32_zero;
        let zero_equiv_32 = upper32_zero
            || (self.is_exact_zero_64() && other.zero_equiv_32)
            || (other.is_exact_zero_64() && self.zero_equiv_32);
        self.bitwise(
            other,
            |left, right| left | right,
            self.known_zero & other.known_zero,
            self.known_one | other.known_one,
            upper32_zero,
            self.sign_ext32 && other.sign_ext32,
            self.nonneg_64 && other.nonneg_64,
            zero_equiv_32,
        )
    }

    fn bitxor(&self, other: &Self) -> Self {
        let upper32_zero = self.upper32_zero && other.upper32_zero;
        let zero_equiv_32 = upper32_zero
            || (self.is_exact_zero_64() && other.zero_equiv_32)
            || (other.is_exact_zero_64() && self.zero_equiv_32);
        self.bitwise(
            other,
            |left, right| left ^ right,
            (self.known_zero & other.known_zero) | (self.known_one & other.known_one),
            (self.known_zero & other.known_one) | (self.known_one & other.known_zero),
            upper32_zero,
            self.sign_ext32 && other.sign_ext32,
            self.nonneg_64 && other.nonneg_64,
            zero_equiv_32,
        )
    }

    fn add_immediate(&self, immediate: i32) -> Self {
        if immediate == 0 {
            return self.clone();
        }
        match &self.value {
            AbstractValue::Concrete(values) => {
                let mut result = Self::concrete(
                    values
                        .iter()
                        .map(|value| value.wrapping_add(immediate as u32)),
                );
                if self.from_static_memory {
                    result.known_zero = 0;
                    result.known_one = 0;
                }
                result.memory_sources = self.memory_sources.clone();
                result.unchanged_static_word_source = None;
                result.bounded_index = !self.from_static_memory && self.bounded_index;
                result.from_bounded_table_load = self.from_bounded_table_load;
                result.through_memory = self.through_memory;
                result.from_static_memory = self.from_static_memory;
                result
            }
            AbstractValue::Stack { root, offsets } => {
                let offsets = SmallSortedSet::from_iter_bounded(
                    offsets.iter().map(|offset| offset.wrapping_add(immediate)),
                    MAX_VALUE_SET,
                );
                match offsets {
                    Some(offsets) => Self {
                        value: AbstractValue::Stack {
                            root: *root,
                            offsets,
                        },
                        known_zero: 0,
                        known_one: 0,
                        memory_sources: self.memory_sources.clone(),
                        unchanged_static_word_source: None,
                        bounded_index: !self.from_static_memory && self.bounded_index,
                        from_bounded_table_load: false,
                        through_memory: self.through_memory,
                        from_static_memory: self.from_static_memory,
                        upper32_zero: false,
                        sign_ext32: false,
                        nonneg_64: false,
                        zero_equiv_32: false,
                        compare_bound: None,
                    },
                    None => Self::unknown(),
                }
            }
            AbstractValue::Unknown => Self::unknown(),
        }
    }

    fn binary(&self, other: &Self, op: impl Fn(u32, u32) -> u32) -> Self {
        let (Some(left), Some(right)) = (self.concrete_values(), other.concrete_values()) else {
            return Self::unknown();
        };
        if left.len().saturating_mul(right.len()) > MAX_VALUE_SET {
            return Self::unknown();
        }
        let values = left
            .iter()
            .flat_map(|left| right.iter().map(|right| op(*left, *right)));
        let mut result = Self::concrete(values);
        let from_static_memory = self.from_static_memory || other.from_static_memory;
        if from_static_memory {
            result.known_zero = 0;
            result.known_one = 0;
        }
        result.memory_sources = self.memory_sources.union(&other.memory_sources);
        result.unchanged_static_word_source = None;
        result.bounded_index = !from_static_memory && (self.bounded_index || other.bounded_index);
        // Preserve jump-table provenance across PIC base addition (table_entry + const_gp)
        // while rejecting arithmetic combining unrelated mutable static words.
        result.from_bounded_table_load = (self.from_bounded_table_load
            && other.non_static_singleton().is_some())
            || (other.from_bounded_table_load && self.non_static_singleton().is_some());
        result.through_memory = self.through_memory || other.through_memory;
        result.from_static_memory = from_static_memory;
        result
    }

    fn shift_left(&self, shift: u32) -> Self {
        let mut result = self.map_concrete(|value| value << shift);
        result.known_zero = (self.known_zero << shift) | ((1u32 << shift) - 1);
        result.known_one = self.known_one << shift;
        result.memory_sources = self.memory_sources.clone();
        result.bounded_index = !self.from_static_memory && self.bounded_index;
        result.from_bounded_table_load = false;
        result.through_memory = self.through_memory;
        result.from_static_memory = self.from_static_memory;
        result.with_sign_ext32_width()
    }

    fn shift_right(&self, shift: u32) -> Self {
        let mut result = self.map_concrete(|value| value >> shift);
        result.known_zero = (self.known_zero >> shift) | (!0u32 << (32 - shift));
        result.known_one = self.known_one >> shift;
        result.memory_sources = self.memory_sources.clone();
        result.bounded_index = !self.from_static_memory && self.bounded_index;
        result.from_bounded_table_load = false;
        result.through_memory = self.through_memory;
        result.from_static_memory = self.from_static_memory;
        result.with_zero_ext32_width()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MemoryLocation {
    Concrete(u32),
    Stack { root: u32, offset: i32 },
}

const TLB_BLOCKER_UNKNOWN_CALL: u8 = 1 << 0;
const TLB_BLOCKER_REVISIT_WIDENED: u8 = 1 << 1;
const TLB_BLOCKER_RANDOM_WRITE: u8 = 1 << 2;
const TLB_BLOCKER_PATH_DISAGREEMENT: u8 = 1 << 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AnalysisState {
    pub(super) registers: [TrackedValue; 32],
    /// Bit `r` is set iff `registers[r].compare_bound.is_some()`. Maintained
    /// strictly on every register mutation so `set_register` skips scanning
    /// all 32 slots when no compare flag is live.
    compare_bound_mask: u32,
    memory: BTreeMap<MemoryLocation, TrackedValue>,
    /// Lazily boxed when any COP0 TLB register is staged non-unknown, and
    /// canonicalized back to `None` when all five slots are plain `Unknown`.
    staged_tlb: Option<Box<[TrackedValue; 5]>>,
    proven_tlb_entries: BTreeMap<u32, TlbWriteProofV1>,
    /// Compact bitmask for unit `TlbTransferBlockerV1` variants so `clobber_callers`
    /// and widening never heap-allocate a `BTreeSet` on ordinary non-TLB paths.
    tlb_blocker_flags: u8,
    tlb_blockers: BTreeSet<TlbTransferBlockerV1>,
}

impl AnalysisState {
    fn at_root(root: u32) -> Self {
        let mut registers = [const { TrackedValue::unknown() }; 32];
        registers[0] = TrackedValue::constant(0).with_zero_ext32_width();
        registers[29] = TrackedValue::stack(root, 0);
        Self {
            registers,
            compare_bound_mask: 0,
            memory: BTreeMap::new(),
            staged_tlb: None,
            proven_tlb_entries: BTreeMap::new(),
            tlb_blocker_flags: 0,
            tlb_blockers: BTreeSet::new(),
        }
    }

    fn set_register(&mut self, register: u8, value: TrackedValue) {
        if register != 0 {
            let bit = 1u32 << register;
            if value.compare_bound.is_some() {
                self.compare_bound_mask |= bit;
            } else {
                self.compare_bound_mask &= !bit;
            }
            self.registers[register as usize] = value;
            // Any pending compare flag whose index register is the one we just
            // overwrote no longer proves a bound on the new value. Invalidate
            // it so a dominating branch can never refine a stale index.
            let mut mask = self.compare_bound_mask;
            while mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                if let Some(bound) = self.registers[idx].compare_bound {
                    if bound.index_reg == register {
                        self.registers[idx].compare_bound = None;
                        self.compare_bound_mask &= !(1u32 << idx);
                    }
                }
            }
        }
        self.registers[0] = TrackedValue::constant(0).with_zero_ext32_width();
    }

    pub(super) fn widened() -> Self {
        let mut registers = [const { TrackedValue::unknown() }; 32];
        registers[0] = TrackedValue::constant(0).with_zero_ext32_width();
        Self {
            registers,
            compare_bound_mask: 0,
            memory: BTreeMap::new(),
            staged_tlb: None,
            proven_tlb_entries: BTreeMap::new(),
            tlb_blocker_flags: TLB_BLOCKER_REVISIT_WIDENED,
            tlb_blockers: BTreeSet::new(),
        }
    }

    fn widened_preserving_tlb(&self) -> Self {
        let mut registers = [const { TrackedValue::unknown() }; 32];
        registers[0] = TrackedValue::constant(0).with_zero_ext32_width();
        Self {
            registers,
            compare_bound_mask: 0,
            memory: BTreeMap::new(),
            staged_tlb: self.staged_tlb.clone(),
            proven_tlb_entries: self.proven_tlb_entries.clone(),
            tlb_blocker_flags: self.tlb_blocker_flags,
            tlb_blockers: self.tlb_blockers.clone(),
        }
    }

    /// Selective revisit widening: widen every register that changed since the
    /// previous visit of the block (and clear tracked memory), while preserving
    /// loop-invariant registers (e.g. a callee-saved callback pointer across a
    /// scanning loop). Any kept register that transitively depends on a widened
    /// register will change on the next visit and widen in turn, and callers
    /// still fall back to full [`Self::widened_preserving_tlb`] after a bounded
    /// number of selective steps.
    fn widened_changed_registers_preserving_tlb(&self, previous: &Self) -> Self {
        let mut registers = self.registers.clone();
        registers[0] = TrackedValue::constant(0).with_zero_ext32_width();
        let mut widened_regs = 0u32;
        for idx in 1..32 {
            if registers[idx] != previous.registers[idx] {
                registers[idx] = TrackedValue::unknown();
                widened_regs |= 1u32 << idx;
            }
        }
        let mut compare_bound_mask = 0u32;
        for (idx, reg) in registers.iter_mut().enumerate().skip(1) {
            if let Some(bound) = reg.compare_bound {
                if (widened_regs & (1u32 << bound.index_reg)) != 0 {
                    reg.compare_bound = None;
                } else {
                    compare_bound_mask |= 1u32 << idx;
                }
            }
        }
        Self {
            registers,
            compare_bound_mask,
            memory: BTreeMap::new(),
            staged_tlb: self.staged_tlb.clone(),
            proven_tlb_entries: self.proven_tlb_entries.clone(),
            tlb_blocker_flags: self.tlb_blocker_flags,
            tlb_blockers: self.tlb_blockers.clone(),
        }
    }

    fn canonicalize_staged_tlb(&mut self) {
        if let Some(slots) = &self.staged_tlb {
            if slots.iter().all(TrackedValue::is_plain_unknown) {
                self.staged_tlb = None;
            }
        }
    }

    fn materialize_tlb_blockers(&self) -> BTreeSet<TlbTransferBlockerV1> {
        let mut blockers = self.tlb_blockers.clone();
        if self.tlb_blocker_flags & TLB_BLOCKER_UNKNOWN_CALL != 0 {
            blockers.insert(TlbTransferBlockerV1::UnknownCallEffects);
        }
        if self.tlb_blocker_flags & TLB_BLOCKER_REVISIT_WIDENED != 0 {
            blockers.insert(TlbTransferBlockerV1::RevisitWidened);
        }
        if self.tlb_blocker_flags & TLB_BLOCKER_RANDOM_WRITE != 0 {
            blockers.insert(TlbTransferBlockerV1::RandomIndexedWrite);
        }
        if self.tlb_blocker_flags & TLB_BLOCKER_PATH_DISAGREEMENT != 0 {
            blockers.insert(TlbTransferBlockerV1::TlbPathDisagreement);
        }
        blockers
    }

    /// Join `other` into `self` in place, returning whether any field changed.
    /// Semantically identical to `*self = self.join(other)` while avoiding
    /// constructing and dropping a fresh `AnalysisState` on converged edges.
    fn join_in_place(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for index in 0..32 {
            if self.registers[index].join_in_place(&other.registers[index]) {
                changed = true;
                let bit = 1u32 << index;
                if self.registers[index].compare_bound.is_some() {
                    self.compare_bound_mask |= bit;
                } else {
                    self.compare_bound_mask &= !bit;
                }
            }
        }
        if !self.memory.is_empty() {
            if other.memory.is_empty() {
                self.memory.clear();
                changed = true;
            } else {
                let before_len = self.memory.len();
                self.memory.retain(|location, left| {
                    let Some(right) = other.memory.get(location) else {
                        return false;
                    };
                    if left.join_in_place(right) {
                        changed = true;
                    }
                    true
                });
                if self.memory.len() != before_len {
                    changed = true;
                }
            }
        }
        match (&mut self.staged_tlb, &other.staged_tlb) {
            (None, _) => {}
            (Some(_), None) => {
                // Joining any staged TLB slot with plain `Unknown` degrades it
                // to plain `Unknown` (all known bits become 0, flags cleared).
                self.staged_tlb = None;
                changed = true;
            }
            (Some(left_slots), Some(right_slots)) => {
                for index in 0..5 {
                    if left_slots[index].join_in_place(&right_slots[index]) {
                        changed = true;
                    }
                }
                self.canonicalize_staged_tlb();
            }
        }
        let tlb_disagreed = self.proven_tlb_entries != other.proven_tlb_entries;
        if tlb_disagreed {
            let before_len = self.proven_tlb_entries.len();
            self.proven_tlb_entries
                .retain(|index, left| other.proven_tlb_entries.get(index) == Some(left));
            if self.proven_tlb_entries.len() != before_len {
                changed = true;
            }
            if self.tlb_blocker_flags & TLB_BLOCKER_PATH_DISAGREEMENT == 0 {
                self.tlb_blocker_flags |= TLB_BLOCKER_PATH_DISAGREEMENT;
                changed = true;
            }
        }
        let merged_flags = self.tlb_blocker_flags | other.tlb_blocker_flags;
        if merged_flags != self.tlb_blocker_flags {
            self.tlb_blocker_flags = merged_flags;
            changed = true;
        }
        if !other.tlb_blockers.is_empty() {
            for blocker in &other.tlb_blockers {
                if self.tlb_blockers.insert(blocker.clone()) {
                    changed = true;
                }
            }
        }
        changed
    }

    fn refine_unsigned_upper_bound(&mut self, register: u8, upper: u32) {
        if upper == 0 || upper as usize > MAX_VALUE_SET {
            return;
        }
        let range = SmallSortedSet::from_iter_bounded(0..upper, MAX_VALUE_SET)
            .expect("upper is checked against MAX_VALUE_SET above");
        let current = &self.registers[register as usize];
        // A `sltiu index,upper` proves only `index < upper` at runtime. When the
        // index's abstract value is a genuine compile-time register constant we
        // may intersect it with `[0,upper)` and select the exact case. But when
        // the index reached us *through a load* -- most commonly a mutable
        // global whose load-image byte was folded to a singleton by
        // `read_static_word` -- that singleton is only the initial value, not a
        // proven runtime value. The proven runtime universe is the whole
        // `[0,upper)` the compiler's own bound check guarantees. Trusting the
        // static singleton would both under-recover the table (one case instead
        // of the full switch) and, worse, could fabricate a wrong exhaustive
        // target if the initial byte selected a different case than runtime.
        // Widening a memory-derived index to the guaranteed range is therefore
        // strictly more sound and recovers the full jump table.
        let values = match current.concrete_values() {
            Some(existing) if !current.through_memory => existing.intersect_sorted(&range),
            _ => range,
        };
        let mut refined = TrackedValue::concrete_set(values).with_zero_ext32_width();
        if !matches!(refined.value, AbstractValue::Unknown) {
            refined.bounded_index = true;
        }
        self.set_register(register, refined);
    }

    fn refine_nonnegative(&mut self, register: u8) {
        if register == 0 {
            return;
        }
        // MIPS-III zero-compare branches (`bltz`/`bgez`/`blez`/`bgtz`) test
        // full 64-bit sign bit 63 (`(gpr as i64) >= 0`), never bit 31 alone.
        self.registers[register as usize].nonneg_64 = true;
    }

    fn clobber_callers(&mut self) {
        for register in [
            1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31,
        ] {
            self.set_register(register, TrackedValue::unknown());
        }
        // An unknown callee may mutate any memory reachable through globals
        // or pointer arguments. Keeping pre-call stores would turn a stale
        // value into a fabricated exhaustive target set.
        self.memory.clear();
        self.staged_tlb = None;
        self.proven_tlb_entries.clear();
        self.tlb_blocker_flags |= TLB_BLOCKER_UNKNOWN_CALL;
    }

    fn staged_tlb_slot(cop0d: u8) -> Option<usize> {
        match cop0d {
            0 => Some(0),
            2 => Some(1),
            3 => Some(2),
            5 => Some(3),
            10 => Some(4),
            _ => None,
        }
    }

    fn stage_tlb_register(&mut self, cop0d: u8, value: TrackedValue) {
        if let Some(slot) = Self::staged_tlb_slot(cop0d) {
            if value.is_plain_unknown() {
                if let Some(slots) = &mut self.staged_tlb {
                    slots[slot] = TrackedValue::unknown();
                    self.canonicalize_staged_tlb();
                }
            } else {
                let slots = self
                    .staged_tlb
                    .get_or_insert_with(|| Box::new([const { TrackedValue::unknown() }; 5]));
                slots[slot] = value;
            }
        }
    }

    fn open_staged_tlb_register(&mut self, cop0d: u8) {
        if let Some(slot) = Self::staged_tlb_slot(cop0d) {
            if let Some(slots) = &mut self.staged_tlb {
                slots[slot] = TrackedValue::unknown();
                self.canonicalize_staged_tlb();
            }
        }
    }

    fn record_tlbwi(&mut self, pc: u32) {
        let empty_tlb = [const { TrackedValue::unknown() }; 5];
        let staged = self.staged_tlb.as_deref().unwrap_or(&empty_tlb);
        let exact = staged
            .iter()
            .map(|value| {
                let values = value.concrete_values()?;
                (values.len() == 1 && !value.from_static_memory)
                    .then_some(*values.first().unwrap())
            })
            .collect::<Option<Vec<_>>>();
        let Some(values) = exact else {
            for (slot, value) in staged.iter().enumerate() {
                let cop0d = [0, 2, 3, 5, 10][slot];
                if value.from_static_memory {
                    self.tlb_blockers
                        .insert(TlbTransferBlockerV1::MutableStaticMemorySource {
                            cop0d,
                            addresses: value.memory_sources.iter().copied().collect(),
                        });
                } else if value.concrete_values().is_none_or(|set| set.len() != 1) {
                    self.tlb_blockers
                        .insert(TlbTransferBlockerV1::TlbSetupOpen { cop0d });
                }
            }
            if let Some(index_values) = staged[0].concrete_values() {
                for index in index_values.iter() {
                    self.proven_tlb_entries.remove(&(index & 31));
                }
            } else {
                self.proven_tlb_entries.clear();
            }
            return;
        };
        let proof = TlbWriteProofV1 {
            tlbwi_pc: pc,
            index_raw: values[0],
            entry_lo0_raw: values[1],
            entry_lo1_raw: values[2],
            page_mask_raw: values[3],
            entry_hi_raw: values[4],
        };
        self.proven_tlb_entries.insert(values[0] & 31, proof);
    }
}

pub(super) fn value_locations(value: &TrackedValue) -> Option<Vec<MemoryLocation>> {
    match &value.value {
        AbstractValue::Concrete(values) => Some(
            values
                .iter()
                .copied()
                .map(MemoryLocation::Concrete)
                .collect(),
        ),
        AbstractValue::Stack { root, offsets } => Some(
            offsets
                .iter()
                .copied()
                .map(|offset| MemoryLocation::Stack {
                    root: *root,
                    offset,
                })
                .collect(),
        ),
        AbstractValue::Unknown => None,
    }
}

pub(super) fn read_static_word(bank_bytes: &[u8], va_start: u32, address: u32) -> Option<u32> {
    let offset = address.checked_sub(va_start)? as usize;
    let bytes = bank_bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

pub(super) struct StaticMemoryTracker<'a> {
    pub(super) mutated: &'a mut BTreeSet<u32>,
    pub(super) newly_mutated: Option<&'a mut Vec<u32>>,
    pub(super) static_reads: Option<&'a mut Vec<u32>>,
}

impl StaticMemoryTracker<'_> {
    fn is_mutated(&self, aligned_word_addr: u32) -> bool {
        self.mutated.contains(&aligned_word_addr)
    }

    fn record_mutation(&mut self, aligned_word_addr: u32) {
        if self.mutated.insert(aligned_word_addr) {
            if let Some(newly) = self.newly_mutated.as_deref_mut() {
                newly.push(aligned_word_addr);
            }
        }
    }

    fn record_static_read(&mut self, aligned_word_addr: u32) {
        if let Some(reads) = self.static_reads.as_deref_mut() {
            reads.push(aligned_word_addr);
        }
    }
}

pub(super) fn load_word(
    state: &AnalysisState,
    address: &TrackedValue,
    bank_bytes: &[u8],
    va_start: u32,
    mut static_tracker: Option<&mut StaticMemoryTracker<'_>>,
    blocked_static_addrs: Option<&BTreeSet<u32>>,
) -> TrackedValue {
    let Some(locations) = value_locations(address) else {
        return TrackedValue::unknown();
    };
    if locations.is_empty() || locations.len() > MAX_VALUE_SET {
        return TrackedValue::unknown();
    }

    let mut loaded: Option<TrackedValue> = None;
    let mut sources = BTreeSet::new();
    let mut read_static = false;
    let mut all_admissible_table_slots = true;
    for location in locations {
        let value = match &location {
            MemoryLocation::Concrete(address) => {
                sources.insert(*address);
                let aligned = *address & !3;
                if let Some(value) = state.memory.get(&location).cloned() {
                    if value.from_static_memory && !value.from_bounded_table_load {
                        all_admissible_table_slots = false;
                    }
                    Some(value)
                } else if blocked_static_addrs.is_some_and(|blocked| blocked.contains(&aligned))
                    || static_tracker.as_deref().is_some_and(|t| t.is_mutated(aligned))
                {
                    None
                } else {
                    read_static = true;
                    if let Some(tracker) = static_tracker.as_deref_mut() {
                        tracker.record_static_read(aligned);
                    }
                    read_static_word(bank_bytes, va_start, *address).map(|word| {
                        let mut value = TrackedValue::constant(word);
                        // Load-image bytes are candidate initial values, not
                        // immutable runtime bits. Keep the concrete value for
                        // diagnostics but require subsequent operations to
                        // establish any known-zero/known-one invariant.
                        value.known_zero = 0;
                        value.known_one = 0;
                        value.unchanged_static_word_source = Some(*address);
                        value
                    })
                }
            }
            MemoryLocation::Stack { .. } => {
                all_admissible_table_slots = false;
                state.memory.get(&location).cloned()
            }
        };
        let Some(value) = value else {
            return TrackedValue::unknown();
        };
        loaded = Some(match loaded {
            Some(previous) => previous.join(&value),
            None => value,
        });
    }

    let mut loaded = loaded.unwrap_or_else(TrackedValue::unknown);
    if matches!(loaded.value, AbstractValue::Unknown) {
        return loaded;
    }
    loaded.memory_sources.extend(sources);
    // Spilled predicates never survive memory round-trips (see `store_word`).
    loaded.compare_bound = None;
    // Only a multi-slot static read addressed by a non-static bounded index
    // where every contributing slot has admissible provenance certifies as a
    // jump table; clear `bounded_index` itself so the loaded value cannot
    // later masquerade as a bounded index into unrelated arithmetic.
    loaded.from_bounded_table_load = address.bounded_index
        && !address.from_static_memory
        && loaded.memory_sources.len() > 1
        && read_static
        && all_admissible_table_slots;
    loaded.bounded_index = false;
    loaded.through_memory = true;
    loaded.from_static_memory |= read_static;
    loaded
}

fn record_concrete_store_words(
    address: &TrackedValue,
    doubleword: bool,
    mut static_tracker: Option<&mut StaticMemoryTracker<'_>>,
) {
    let Some(tracker) = static_tracker.as_deref_mut() else {
        return;
    };
    if let Some(addrs) = address.concrete_values() {
        for &addr in addrs.iter() {
            if doubleword {
                let dw = addr & !7;
                tracker.record_mutation(dw);
                tracker.record_mutation(dw.wrapping_add(4));
            } else {
                tracker.record_mutation(addr & !3);
            }
        }
    }
}

pub(super) fn store_word(
    state: &mut AnalysisState,
    address: &TrackedValue,
    mut value: TrackedValue,
    static_tracker: Option<&mut StaticMemoryTracker<'_>>,
) {
    record_concrete_store_words(address, false, static_tracker);
    // Relational compare bounds reference live registers that may be rewritten
    // while the predicate sits in memory; strip them on every store.
    value.compare_bound = None;
    if address.from_static_memory {
        // An address derived from an unproven mutable static load is only an
        // initial pointer value, never a proven exact store destination.
        state.memory.clear();
        return;
    }
    let Some(locations) = value_locations(address) else {
        // The store may alias any exact stack/global value we retained.
        // Forgetting those values is the only sound bounded response.
        state.memory.clear();
        return;
    };
    if locations.len() != 1 {
        state.memory.clear();
        return;
    }
    state.memory.insert(locations[0].clone(), value);
}

fn invalidate_partial_or_wide_store(
    state: &mut AnalysisState,
    address: &TrackedValue,
    doubleword: bool,
    static_tracker: Option<&mut StaticMemoryTracker<'_>>,
) {
    record_concrete_store_words(address, doubleword, static_tracker);
    if address.from_static_memory {
        state.memory.clear();
        return;
    }
    let Some(locations) = value_locations(address) else {
        state.memory.clear();
        return;
    };
    for loc in locations {
        match loc {
            MemoryLocation::Concrete(addr) => {
                if doubleword {
                    let dw = addr & !7;
                    state
                        .memory
                        .insert(MemoryLocation::Concrete(dw), TrackedValue::unknown());
                    state.memory.insert(
                        MemoryLocation::Concrete(dw.wrapping_add(4)),
                        TrackedValue::unknown(),
                    );
                } else {
                    let aligned = addr & !3;
                    state
                        .memory
                        .insert(MemoryLocation::Concrete(aligned), TrackedValue::unknown());
                }
            }
            MemoryLocation::Stack { root, offset } => {
                if doubleword {
                    let dw = offset & !7;
                    state.memory.remove(&MemoryLocation::Stack {
                        root,
                        offset: dw,
                    });
                    state.memory.remove(&MemoryLocation::Stack {
                        root,
                        offset: dw.wrapping_add(4),
                    });
                } else {
                    let aligned = offset & !3;
                    state.memory.remove(&MemoryLocation::Stack {
                        root,
                        offset: aligned,
                    });
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_instruction(
    state: &mut AnalysisState,
    pc: u32,
    word: u32,
    bank_bytes: &[u8],
    va_start: u32,
    static_tracker: Option<&mut StaticMemoryTracker<'_>>,
    blocked_static_addrs: Option<&BTreeSet<u32>>,
) {
    // `Mtc0`, `Dmtc0`, `Tlbwi`, `Tlbwr`, `Tlbp`, and `Tlbr` are the only
    // decoded instructions this function acts on, and the decoder produces
    // every one of them solely under COP0's opcode `0x10`; any other opcode
    // reaches the `_ => {}` arm, so skip the decode entirely.
    if word >> 26 == 0x10 {
        match decode(word) {
            Instruction::Mtc0 { rt, cop0d } => {
                state.stage_tlb_register(cop0d, state.registers[rt as usize].clone());
            }
            Instruction::Dmtc0 { cop0d, .. } => {
                if AnalysisState::staged_tlb_slot(cop0d).is_some() {
                    state.open_staged_tlb_register(cop0d);
                    state
                        .tlb_blockers
                        .insert(TlbTransferBlockerV1::Dmtc0Unsupported { cop0d });
                }
            }
            Instruction::Tlbwi => state.record_tlbwi(pc),
            Instruction::Tlbwr => {
                state.proven_tlb_entries.clear();
                state.tlb_blocker_flags |= TLB_BLOCKER_RANDOM_WRITE;
            }
            Instruction::Tlbp => state.open_staged_tlb_register(0),
            Instruction::Tlbr => {
                for cop0d in [2, 3, 5, 10] {
                    state.open_staged_tlb_register(cop0d);
                }
            }
            _ => {}
        }
    }
    let opcode = (word >> 26) & 0x3f;
    let rs = ((word >> 21) & 0x1f) as u8;
    let rt = ((word >> 16) & 0x1f) as u8;
    let rd = ((word >> 11) & 0x1f) as u8;
    let shift = (word >> 6) & 0x1f;
    let immediate = (word & 0xffff) as i16 as i32;

    match opcode {
        0x00 => match word & 0x3f {
            0x00 if shift == 0 => {
                let value = state.registers[rt as usize].clone().with_sign_ext32_width();
                state.set_register(rd, value);
            }
            0x00 => {
                let value = state.registers[rt as usize].shift_left(shift);
                state.set_register(rd, value);
            }
            0x02 if shift == 0 => {
                let value = state.registers[rt as usize].clone().with_sign_ext32_width();
                state.set_register(rd, value);
            }
            0x02 => {
                let value = state.registers[rt as usize].shift_right(shift);
                state.set_register(rd, value);
            }
            0x20 | 0x21 if rt == 0 => {
                let value = state.registers[rs as usize].clone().with_sign_ext32_width();
                state.set_register(rd, value);
            }
            0x20 | 0x21 if rs == 0 => {
                let value = state.registers[rt as usize].clone().with_sign_ext32_width();
                state.set_register(rd, value);
            }
            0x20 | 0x21 => {
                let value = state.registers[rs as usize]
                    .binary(&state.registers[rt as usize], u32::wrapping_add)
                    .with_sign_ext32_width();
                state.set_register(rd, value);
            }
            0x2c | 0x2d if rt == 0 => {
                state.set_register(rd, state.registers[rs as usize].clone());
            }
            0x2c | 0x2d if rs == 0 => {
                state.set_register(rd, state.registers[rt as usize].clone());
            }
            0x2c | 0x2d => {
                let value = state.registers[rs as usize]
                    .binary(&state.registers[rt as usize], u32::wrapping_add);
                state.set_register(rd, value);
            }
            0x22 | 0x23 if rt == 0 => {
                let value = state.registers[rs as usize].clone().with_sign_ext32_width();
                state.set_register(rd, value);
            }
            0x22 | 0x23 => {
                let value = state.registers[rs as usize]
                    .binary(&state.registers[rt as usize], u32::wrapping_sub)
                    .with_sign_ext32_width();
                state.set_register(rd, value);
            }
            0x2e | 0x2f if rt == 0 => {
                state.set_register(rd, state.registers[rs as usize].clone());
            }
            0x2e | 0x2f => {
                let value = state.registers[rs as usize]
                    .binary(&state.registers[rt as usize], u32::wrapping_sub);
                state.set_register(rd, value);
            }
            0x24 if rt == 0 => {
                state.set_register(rd, TrackedValue::constant(0).with_zero_ext32_width());
            }
            0x24 if rs == 0 => {
                state.set_register(rd, TrackedValue::constant(0).with_zero_ext32_width());
            }
            0x24 => {
                let value = state.registers[rs as usize].bitand(&state.registers[rt as usize]);
                state.set_register(rd, value);
            }
            0x25 if rt == 0 => {
                state.set_register(rd, state.registers[rs as usize].clone());
            }
            0x25 if rs == 0 => {
                state.set_register(rd, state.registers[rt as usize].clone());
            }
            0x25 => {
                let value = state.registers[rs as usize].bitor(&state.registers[rt as usize]);
                state.set_register(rd, value);
            }
            0x26 => {
                let value = state.registers[rs as usize].bitxor(&state.registers[rt as usize]);
                state.set_register(rd, value);
            }
            0x2a => {
                let value = if rs == rt {
                    TrackedValue::constant(0).with_zero_ext32_width()
                } else {
                    let lhs = &state.registers[rs as usize];
                    let rhs = &state.registers[rt as usize];
                    let bound = rhs
                        .non_static_u32_singleton()
                        .filter(|&c| c > 0 && (c as usize) <= MAX_VALUE_SET && rs != 0)
                        .map(|c| CompareBound {
                            index_reg: rs,
                            upper: c,
                            kind: CompareBoundKind::SignedLt,
                        })
                        .or_else(|| {
                            lhs.non_static_u32_singleton()
                                .filter(|&c| (c as usize) < MAX_VALUE_SET && rt != 0)
                                .map(|c| CompareBound {
                                    index_reg: rt,
                                    upper: c + 1,
                                    kind: CompareBoundKind::SignedGtConst,
                                })
                        });
                    if !lhs.from_static_memory
                        && !rhs.from_static_memory
                        && (lhs.upper32_zero || lhs.sign_ext32)
                        && (rhs.upper32_zero || rhs.sign_ext32)
                    {
                        if let (Some(l), Some(r)) = (lhs.concrete_values(), rhs.concrete_values()) {
                            if l.len().saturating_mul(r.len()) <= MAX_VALUE_SET {
                                // Both operands have exact 64-bit representations (either
                                // 32-bit zero-extended or canonical 32-bit sign-extended).
                                let mut res = TrackedValue::concrete(l.iter().flat_map(|&lv| {
                                    let l64 = lhs.exact_u64_of(lv).expect("exact 64-bit lhs") as i64;
                                    r.iter().map(move |&rv| {
                                        let r64 =
                                            rhs.exact_u64_of(rv).expect("exact 64-bit rhs") as i64;
                                        u32::from(l64 < r64)
                                    })
                                }))
                                .with_zero_ext32_width();
                                res.compare_bound = bound;
                                res
                            } else {
                                TrackedValue::compare_flag(bound)
                            }
                        } else {
                            TrackedValue::compare_flag(bound)
                        }
                    } else {
                        TrackedValue::compare_flag(bound)
                    }
                };
                state.set_register(rd, value);
            }
            0x2b => {
                let value = if rs == rt {
                    TrackedValue::constant(0).with_zero_ext32_width()
                } else {
                    let lhs = &state.registers[rs as usize];
                    let rhs = &state.registers[rt as usize];
                    let bound = rhs
                        .non_static_u32_singleton()
                        .filter(|&c| c > 0 && (c as usize) <= MAX_VALUE_SET && rs != 0)
                        .map(|c| CompareBound {
                            index_reg: rs,
                            upper: c,
                            kind: CompareBoundKind::UnsignedLt,
                        })
                        .or_else(|| {
                            lhs.non_static_u32_singleton()
                                .filter(|&c| (c as usize) < MAX_VALUE_SET && rt != 0)
                                .map(|c| CompareBound {
                                    index_reg: rt,
                                    upper: c + 1,
                                    kind: CompareBoundKind::UnsignedGtConst,
                                })
                        });
                    if !lhs.from_static_memory
                        && !rhs.from_static_memory
                        && (lhs.upper32_zero || lhs.sign_ext32)
                        && (rhs.upper32_zero || rhs.sign_ext32)
                    {
                        if let (Some(l), Some(r)) = (lhs.concrete_values(), rhs.concrete_values()) {
                            if l.len().saturating_mul(r.len()) <= MAX_VALUE_SET {
                                let mut res = TrackedValue::concrete(l.iter().flat_map(|&lv| {
                                    let l64 = lhs.exact_u64_of(lv).expect("exact 64-bit lhs");
                                    r.iter().map(move |&rv| {
                                        let r64 = rhs.exact_u64_of(rv).expect("exact 64-bit rhs");
                                        u32::from(l64 < r64)
                                    })
                                }))
                                .with_zero_ext32_width();
                                res.compare_bound = bound;
                                res
                            } else {
                                TrackedValue::compare_flag(bound)
                            }
                        } else {
                            TrackedValue::compare_flag(bound)
                        }
                    } else {
                        TrackedValue::compare_flag(bound)
                    }
                };
                state.set_register(rd, value);
            }
            0x09 => state.set_register(
                rd,
                TrackedValue::constant(pc.wrapping_add(8)).with_sign_ext32_width(),
            ),
            0x08 | 0x0c | 0x0d => {}
            _ if rd != 0 => state.set_register(rd, TrackedValue::unknown()),
            _ => {}
        },
        0x0f => state.set_register(
            rt,
            TrackedValue::constant((word & 0xffff) << 16).with_sign_ext32_width(),
        ),
        0x08 | 0x09 => {
            let value = state.registers[rs as usize]
                .add_immediate(immediate)
                .with_sign_ext32_width();
            state.set_register(rt, value);
        }
        0x18 | 0x19 => {
            let value = state.registers[rs as usize].add_immediate(immediate);
            state.set_register(rt, value);
        }
        0x0c => {
            let mask = word & 0xffff;
            let mask_val = TrackedValue::constant(mask).with_zero_ext32_width();
            let src = &state.registers[rs as usize];
            let value = if matches!(src.value, AbstractValue::Unknown) || src.from_static_memory {
                let base_kz = if src.from_static_memory { 0 } else { src.known_zero };
                let base_ko = if src.from_static_memory { 0 } else { src.known_one };
                let free_bits = mask & !base_kz & !base_ko;
                let forced_one = mask & base_ko & !base_kz;
                let popcount = free_bits.count_ones();
                if (1..=6).contains(&popcount) {
                    let mut out = Vec::with_capacity(1usize << popcount);
                    out.push(forced_one);
                    let mut rem = free_bits;
                    while rem != 0 {
                        let lsb = 1u32 << rem.trailing_zeros();
                        rem &= rem - 1;
                        for idx in 0..out.len() {
                            out.push(out[idx] | lsb);
                        }
                    }
                    let mut bounded = TrackedValue::concrete_set(SmallSortedSet::from_sorted_vec(out))
                        .with_zero_ext32_width();
                    bounded.bounded_index = true;
                    bounded
                } else {
                    src.bitand(&mask_val)
                }
            } else {
                src.bitand(&mask_val)
            };
            state.set_register(rt, value);
        }
        0x0d => {
            let immediate = word & 0xffff;
            let value = if immediate == 0 {
                state.registers[rs as usize].clone()
            } else {
                state.registers[rs as usize]
                    .bitor(&TrackedValue::constant(immediate).with_zero_ext32_width())
            };
            state.set_register(rt, value);
        }
        0x0e => {
            let immediate = word & 0xffff;
            let value = state.registers[rs as usize]
                .bitxor(&TrackedValue::constant(immediate).with_zero_ext32_width());
            state.set_register(rt, value);
        }
        0x23 => {
            let address = state.registers[rs as usize].add_immediate(immediate);
            let value = load_word(
                state,
                &address,
                bank_bytes,
                va_start,
                static_tracker,
                blocked_static_addrs,
            )
            .with_sign_ext32_width();
            state.set_register(rt, value);
        }
        0x27 => {
            let address = state.registers[rs as usize].add_immediate(immediate);
            let value = load_word(
                state,
                &address,
                bank_bytes,
                va_start,
                static_tracker,
                blocked_static_addrs,
            )
            .with_zero_ext32_width();
            state.set_register(rt, value);
        }
        0x2b => {
            let address = state.registers[rs as usize].add_immediate(immediate);
            let value = state.registers[rt as usize].clone();
            store_word(state, &address, value, static_tracker);
        }
        0x28..=0x2a | 0x2e | 0x39 => {
            let address = state.registers[rs as usize].add_immediate(immediate);
            invalidate_partial_or_wide_store(state, &address, false, static_tracker);
        }
        0x2c | 0x2d | 0x3d | 0x3f => {
            let address = state.registers[rs as usize].add_immediate(immediate);
            invalidate_partial_or_wide_store(state, &address, true, static_tracker);
        }
        0x38 => {
            let address = state.registers[rs as usize].add_immediate(immediate);
            invalidate_partial_or_wide_store(state, &address, false, static_tracker);
            state.set_register(rt, TrackedValue::unknown());
        }
        0x3c => {
            let address = state.registers[rs as usize].add_immediate(immediate);
            invalidate_partial_or_wide_store(state, &address, true, static_tracker);
            state.set_register(rt, TrackedValue::unknown());
        }
        0x03 => state.set_register(
            31,
            TrackedValue::constant(pc.wrapping_add(8)).with_sign_ext32_width(),
        ),
        0x01 if matches!(rt, 0x10..=0x13) => {
            state.set_register(
                31,
                TrackedValue::constant(pc.wrapping_add(8)).with_sign_ext32_width(),
            );
        }
        0x0a => {
            let src = &state.registers[rs as usize];
            let bound = (rs != 0 && immediate > 0 && (immediate as usize) <= MAX_VALUE_SET)
                .then_some(CompareBound {
                    index_reg: rs,
                    upper: immediate as u32,
                    kind: CompareBoundKind::SignedLt,
                });
            let value = match (!src.from_static_memory && src.upper32_zero)
                .then(|| src.concrete_values())
                .flatten()
            {
                Some(vals) => {
                    let imm_i64 = i64::from(immediate);
                    let mut res = TrackedValue::concrete(
                        vals.iter().map(|&v| u32::from(i64::from(v) < imm_i64)),
                    )
                    .with_zero_ext32_width();
                    res.compare_bound = bound;
                    res
                }
                None => TrackedValue::compare_flag(bound),
            };
            state.set_register(rt, value);
        }
        0x0b => {
            let imm_u64 = i64::from(immediate) as u64;
            let src = &state.registers[rs as usize];
            let bound = (rs != 0 && immediate > 0 && (immediate as usize) <= MAX_VALUE_SET)
                .then_some(CompareBound {
                    index_reg: rs,
                    upper: immediate as u32,
                    kind: CompareBoundKind::UnsignedLt,
                });
            let value = match (!src.from_static_memory && src.upper32_zero)
                .then(|| src.concrete_values())
                .flatten()
            {
                Some(vals) => {
                    let mut res = TrackedValue::concrete(
                        vals.iter().map(|&v| u32::from(u64::from(v) < imm_u64)),
                    )
                    .with_zero_ext32_width();
                    res.compare_bound = bound;
                    res
                }
                None => TrackedValue::compare_flag(bound),
            };
            state.set_register(rt, value);
        }
        0x24 => {
            state.set_register(
                rt,
                TrackedValue::known_zero(0xffff_ff00).with_zero_ext32_width(),
            );
        }
        0x25 => {
            state.set_register(
                rt,
                TrackedValue::known_zero(0xffff_0000).with_zero_ext32_width(),
            );
        }
        0x1a | 0x1b | 0x20..=0x22 | 0x26 | 0x30 | 0x34 | 0x37 => {
            state.set_register(rt, TrackedValue::unknown());
        }
        0x10 if rs == 0 && rd == 12 => {
            state.set_register(rt, TrackedValue::known_zero(COP0_STATUS_BEV));
        }
        0x10..=0x13 if matches!(rs, 0x00..=0x02) => {
            state.set_register(rt, TrackedValue::unknown());
        }
        _ => {}
    }
}

pub(super) fn read_block_words(block: &BasicBlock, bank_bytes: &[u8], va_start: u32) -> Vec<(u32, u32)> {
    let mut words = Vec::new();
    let mut pc = block.start_va;
    while pc < block.end_va {
        let Some(offset) = pc.checked_sub(va_start).map(|offset| offset as usize) else {
            break;
        };
        let Some(bytes) = bank_bytes.get(offset..offset.saturating_add(4)) else {
            break;
        };
        words.push((pc, u32::from_be_bytes(bytes.try_into().unwrap())));
        pc = pc.wrapping_add(4);
    }
    words
}

pub(crate) fn written_gpr(word: u32) -> Option<u8> {
    let opcode = word >> 26;
    let rs = ((word >> 21) & 0x1f) as u8;
    let rt = ((word >> 16) & 0x1f) as u8;
    let rd = ((word >> 11) & 0x1f) as u8;
    match opcode {
        0x00 => (rd != 0).then_some(rd),
        0x01 if matches!(rt, 0x10..=0x13) => Some(31),
        0x03 => Some(31),
        0x08..=0x0f | 0x18..=0x1b | 0x20..=0x27 | 0x30..=0x38 | 0x3c => (rt != 0).then_some(rt),
        0x10..=0x13 if matches!(rs, 0x00..=0x02) => (rt != 0).then_some(rt),
        _ => None,
    }
}

/// The guarded successor and register proven non-negative (`>= 0`, sign bit 0)
/// by a zero-comparison branch (`bltz`/`bltzl`/`bgez`/`bgezl`/`blez`/`blezl`/`bgtz`/`bgtzl`).
pub(super) fn branch_nonneg_refinement(
    words: &[(u32, u32)],
    terminator: &BlockTerminator,
) -> Option<(u32, u8)> {
    let (target, fallthrough) = match terminator {
        BlockTerminator::Branch {
            target,
            fallthrough,
            ..
        }
        | BlockTerminator::BranchLikely {
            target,
            fallthrough,
            ..
        } => (*target, *fallthrough),
        _ => return None,
    };
    if target == fallthrough {
        return None;
    }
    let &(_, branch) = words.get(words.len().checked_sub(2)?)?;
    let rs = ((branch >> 21) & 0x1f) as u8;
    if rs == 0 {
        return None;
    }
    let rt = ((branch >> 16) & 0x1f) as u8;
    match (branch >> 26, rt) {
        (0x01, 0x00 | 0x02) => Some((fallthrough, rs)), // bltz / bltzl
        (0x01, 0x01 | 0x03) => Some((target, rs)),      // bgez / bgezl
        (0x06 | 0x16, 0x00) => Some((fallthrough, rs)), // blez / blezl
        (0x07 | 0x17, 0x00) => Some((target, rs)),      // bgtz / bgtzl
        _ => None,
    }
}

/// The guarded successor and `(index_register, upper)` bound proved by a block
/// terminating in `beq`/`bne`/`beql`/`bnel $pred,$zero` whose `$pred` carries a
/// [`CompareBound`]. `state` is the register file immediately before the
/// branch's delay slot -- the point at which `$pred` still holds the value the
/// branch tested. Signed bounds require `index_reg` to be proven non-negative
/// (`known_zero & 0x8000_0000 != 0`) at the pre-delay point; otherwise they fail
/// closed.
pub(super) fn threaded_branch_bound(
    state: &AnalysisState,
    words: &[(u32, u32)],
    terminator: &BlockTerminator,
) -> Option<(u32, u8, u32)> {
    let (target, fallthrough) = match terminator {
        BlockTerminator::Branch {
            target,
            fallthrough,
            ..
        }
        | BlockTerminator::BranchLikely {
            target,
            fallthrough,
            ..
        } => (*target, *fallthrough),
        _ => return None,
    };
    if target == fallthrough {
        return None;
    }
    let &(_, branch) = words.get(words.len().checked_sub(2)?)?;
    let opcode = branch >> 26;
    if !matches!(opcode, 0x04 | 0x05 | 0x14 | 0x15) {
        return None;
    }
    let branch_rs = ((branch >> 21) & 0x1f) as u8;
    let branch_rt = ((branch >> 16) & 0x1f) as u8;
    let predicate = if branch_rs == 0 {
        branch_rt
    } else if branch_rt == 0 {
        branch_rs
    } else {
        return None;
    };
    if predicate == 0 {
        return None;
    }
    let bound = state.registers[predicate as usize].compare_bound?;
    let is_beq = matches!(opcode, 0x04 | 0x14);
    let valid_successor = match bound.kind {
        CompareBoundKind::UnsignedLt => {
            if is_beq {
                fallthrough
            } else {
                target
            }
        }
        CompareBoundKind::UnsignedGtConst => {
            if is_beq {
                target
            } else {
                fallthrough
            }
        }
        CompareBoundKind::SignedLt => {
            if !state.registers[bound.index_reg as usize].nonneg_64 {
                return None;
            }
            if is_beq {
                fallthrough
            } else {
                target
            }
        }
        CompareBoundKind::SignedGtConst => {
            if !state.registers[bound.index_reg as usize].nonneg_64 {
                return None;
            }
            if is_beq {
                target
            } else {
                fallthrough
            }
        }
    };
    Some((valid_successor, bound.index_reg, bound.upper))
}

pub(super) fn branch_bound(words: &[(u32, u32)], terminator: &BlockTerminator) -> Option<(u32, u8, u32)> {
    let (target, fallthrough) = match terminator {
        BlockTerminator::Branch {
            target,
            fallthrough,
            ..
        }
        | BlockTerminator::BranchLikely {
            target,
            fallthrough,
            ..
        } => (*target, *fallthrough),
        _ => return None,
    };
    if target == fallthrough {
        return None;
    }
    let &(_, branch) = words.get(words.len().checked_sub(2)?)?;
    let opcode = branch >> 26;
    if !matches!(opcode, 0x04 | 0x05 | 0x14 | 0x15) {
        return None;
    }
    let branch_rs = ((branch >> 21) & 0x1f) as u8;
    let branch_rt = ((branch >> 16) & 0x1f) as u8;
    let predicate = if branch_rs == 0 {
        branch_rt
    } else if branch_rt == 0 {
        branch_rs
    } else {
        return None;
    };
    if predicate == 0 {
        return None;
    }
    let before_branch = &words[..words.len().saturating_sub(2)];
    let sltiu_index = before_branch
        .iter()
        .rposition(|(_, word)| written_gpr(*word) == Some(predicate))?;
    let (_, sltiu) = before_branch[sltiu_index];
    if sltiu >> 26 != 0x0b {
        return None;
    }
    let index = ((sltiu >> 21) & 0x1f) as u8;
    if index == 0
        || index == predicate
        || before_branch[sltiu_index + 1..]
            .iter()
            .any(|(_, word)| written_gpr(*word) == Some(index))
    {
        return None;
    }
    let upper = (sltiu & 0xffff) as i16 as i32 as u32;
    if upper == 0 || (upper as usize) > MAX_VALUE_SET {
        return None;
    }
    let is_beq = matches!(opcode, 0x04 | 0x14);
    let valid_successor = if is_beq { fallthrough } else { target };
    Some((valid_successor, index, upper))
}

/// Identify `beq`/`bne`/`beql`/`bnel` comparing a non-zero register against
/// `$zero`, returning `(zero_successor, nonzero_successor, register)`.
///
/// Skips `target == fallthrough` because both outcomes land at the same PC.
pub(super) fn branch_zero_refinement(
    words: &[(u32, u32)],
    terminator: &BlockTerminator,
) -> Option<(u32, u32, u8)> {
    let (target, fallthrough) = match terminator {
        BlockTerminator::Branch {
            target,
            fallthrough,
            ..
        }
        | BlockTerminator::BranchLikely {
            target,
            fallthrough,
            ..
        } => (*target, *fallthrough),
        _ => return None,
    };
    if target == fallthrough {
        return None;
    }
    let &(_, branch) = words.get(words.len().checked_sub(2)?)?;
    let opcode = branch >> 26;
    if !matches!(opcode, 0x04 | 0x05 | 0x14 | 0x15) {
        return None;
    }
    let branch_rs = ((branch >> 21) & 0x1f) as u8;
    let branch_rt = ((branch >> 16) & 0x1f) as u8;
    let register = if branch_rs == 0 {
        branch_rt
    } else if branch_rt == 0 {
        branch_rs
    } else {
        return None;
    };
    if register == 0 {
        return None;
    }
    let is_beq = matches!(opcode, 0x04 | 0x14);
    let (zero_succ, nonzero_succ) = if is_beq {
        (target, fallthrough)
    } else {
        (fallthrough, target)
    };
    Some((zero_succ, nonzero_succ, register))
}

#[derive(Debug, Clone)]
pub(super) enum BranchEdgeTransfer {
    /// Ordinary post-delay state carries across without cloning.
    Carry,
    /// Edge-specific refined outgoing state.
    Refined(AnalysisState),
    /// Branch condition is provably impossible on this edge; do not enqueue.
    Infeasible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZeroGuardOutcome {
    WidenUnknown,
    RemoveZero,
    Infeasible,
}

fn evaluate_zero_guard(
    state: &AnalysisState,
    successor: u32,
    zero_guard: Option<(u32, u32, u8)>,
) -> Option<(u8, ZeroGuardOutcome)> {
    let (zero_succ, nonzero_succ, register) = zero_guard?;
    let value = &state.registers[register as usize];
    if successor == zero_succ {
        if !value.from_static_memory {
            let impossible_by_bits = value.known_one != 0;
            let impossible_by_set = value.zero_equiv_32
                && value
                    .concrete_values()
                    .is_some_and(|set| !set.iter().any(|&v| v == 0));
            if impossible_by_bits || impossible_by_set {
                return Some((register, ZeroGuardOutcome::Infeasible));
            }
        }
        None
    } else if successor == nonzero_succ {
        let has_zero = value
            .concrete_values()
            .is_some_and(|set| set.iter().any(|&v| v == 0));
        if !has_zero {
            return None;
        }
        if value.from_static_memory {
            // Static-memory values are ROM-initial words that runtime writes
            // may replace with non-zero pointers. Never mark the non-zero edge
            // infeasible; widen to Unknown so the stale ROM-initial 0 cannot
            // poison a null-guarded dereference (`if (p != NULL) p->fn();`).
            Some((register, ZeroGuardOutcome::WidenUnknown))
        } else if value.zero_equiv_32 {
            let set = value.concrete_values().expect("checked above");
            if set.len() == 1 {
                Some((register, ZeroGuardOutcome::Infeasible))
            } else {
                Some((register, ZeroGuardOutcome::RemoveZero))
            }
        } else {
            None
        }
    } else {
        None
    }
}

fn apply_zero_guard_outcome(state: &mut AnalysisState, register: u8, outcome: ZeroGuardOutcome) {
    match outcome {
        ZeroGuardOutcome::Infeasible => {}
        ZeroGuardOutcome::WidenUnknown => {
            state.set_register(register, TrackedValue::unknown());
        }
        ZeroGuardOutcome::RemoveZero => {
            let current = &state.registers[register as usize];
            if let Some(set) = current.concrete_values() {
                let remaining: Vec<u32> = set.iter().copied().filter(|&v| v != 0).collect();
                if !remaining.is_empty() {
                    let mut refined =
                        TrackedValue::concrete_set(SmallSortedSet::from_sorted_vec(remaining));
                    refined.memory_sources = current.memory_sources.clone();
                    refined.bounded_index = current.bounded_index;
                    refined.from_bounded_table_load = current.from_bounded_table_load;
                    refined.through_memory = current.through_memory;
                    refined.from_static_memory = false;
                    refined.zero_equiv_32 = current.zero_equiv_32;
                    refined.upper32_zero = current.upper32_zero
                        || (current.zero_equiv_32 && (refined.known_zero & 0x8000_0000) != 0);
                    refined.sign_ext32 = current.sign_ext32
                        || (refined.upper32_zero && (refined.known_zero & 0x8000_0000) != 0);
                    refined.nonneg_64 = current.nonneg_64 || refined.upper32_zero;
                    refined.compare_bound = current.compare_bound;
                    state.registers[register as usize] = refined;
                }
            }
        }
    }
}

/// Compute the edge-specific outgoing state for `block -> successor` when any
/// likely-branch delay-slot annulment, sign-bit refinement, zero-guard
/// refinement, or compare-bound refinement applies; returns
/// [`BranchEdgeTransfer::Carry`] when the ordinary post-delay state carries
/// straight across without cloning, or [`BranchEdgeTransfer::Infeasible`] when
/// the branch condition is provably impossible on this edge.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_branch_edge_transfer(
    pre_delay: Option<&AnalysisState>,
    post_delay: &AnalysisState,
    words: &[(u32, u32)],
    successor: u32,
    annuls_delay_slot: bool,
    clobbers_callers: bool,
    bound: Option<(u32, u8, u32)>,
    nonneg: Option<(u32, u8)>,
    zero_guard: Option<(u32, u32, u8)>,
    bank_bytes: &[u8],
    va_start: u32,
    static_tracker: Option<&mut StaticMemoryTracker<'_>>,
    blocked_static_addrs: Option<&BTreeSet<u32>>,
) -> BranchEdgeTransfer {
    debug_assert!(
        !annuls_delay_slot || pre_delay.is_some() || words.is_empty(),
        "annulling branch edge must capture pre_delay before executing the delay slot"
    );
    let annuls_delay_slot = annuls_delay_slot && pre_delay.is_some();
    let edge_bound = bound
        .filter(|&(valid_successor, _, _)| valid_successor == successor)
        .map(|(_, register, upper)| (register, upper));
    let edge_nonneg = nonneg
        .filter(|&(valid_successor, _)| valid_successor == successor)
        .map(|(_, register)| register);
    let edge_zero = pre_delay.and_then(|pre| evaluate_zero_guard(pre, successor, zero_guard));
    if matches!(edge_zero, Some((_, ZeroGuardOutcome::Infeasible))) {
        return BranchEdgeTransfer::Infeasible;
    }
    if !annuls_delay_slot
        && !clobbers_callers
        && edge_bound.is_none()
        && edge_nonneg.is_none()
        && edge_zero.is_none()
    {
        return BranchEdgeTransfer::Carry;
    }
    if let Some(pre) = pre_delay {
        let mut edge_state = pre.clone();
        if let Some((register, outcome)) = edge_zero {
            apply_zero_guard_outcome(&mut edge_state, register, outcome);
        }
        if let Some(register) = edge_nonneg {
            edge_state.refine_nonnegative(register);
        }
        if let Some((register, upper)) = edge_bound {
            edge_state.refine_unsigned_upper_bound(register, upper);
        }
        if clobbers_callers && annuls_delay_slot {
            // Linked likely branch (`bgezall`/`bltzall`) fallthrough merges two
            // real executions: (1) not-taken with delay slot annulled, and
            // (2) taken with delay slot executed, callee called, and returned
            // to fallthrough. Joining both prevents a callee-saved write in the
            // taken delay slot from being lost on return.
            let mut not_taken = edge_state.clone();
            if let Some(&(delay_pc, delay_word)) = words.last() {
                execute_instruction(
                    &mut edge_state,
                    delay_pc,
                    delay_word,
                    bank_bytes,
                    va_start,
                    static_tracker,
                    blocked_static_addrs,
                );
            }
            edge_state.clobber_callers();
            not_taken.join_in_place(&edge_state);
            return BranchEdgeTransfer::Refined(not_taken);
        }
        if !annuls_delay_slot {
            if let Some(&(delay_pc, delay_word)) = words.last() {
                execute_instruction(
                    &mut edge_state,
                    delay_pc,
                    delay_word,
                    bank_bytes,
                    va_start,
                    static_tracker,
                    blocked_static_addrs,
                );
            }
        }
        if clobbers_callers {
            edge_state.clobber_callers();
        }
        BranchEdgeTransfer::Refined(edge_state)
    } else {
        let mut outgoing = post_delay.clone();
        if let Some(register) = edge_nonneg {
            outgoing.refine_nonnegative(register);
        }
        if let Some((register, upper)) = edge_bound {
            outgoing.refine_unsigned_upper_bound(register, upper);
        }
        if clobbers_callers {
            outgoing.clobber_callers();
        }
        BranchEdgeTransfer::Refined(outgoing)
    }
}

/// Outgoing CFG edges as `(successor_va, annuls_delay_slot)`. Keeping the
/// likely-branch annulment bit on each edge preserves both the executed-slot
/// and annulled-slot outcomes even when `target == fallthrough`.
pub(super) fn block_successor_edges(block: &BasicBlock) -> Vec<(u32, bool)> {
    match &block.terminator {
        BlockTerminator::Fallthrough { next } => vec![(*next, false)],
        BlockTerminator::Tail { target } | BlockTerminator::UnconditionalBranch { target } => {
            vec![(*target, false)]
        }
        BlockTerminator::UntakenBranch {
            fallthrough,
            likely,
            ..
        } => vec![(*fallthrough, *likely)],
        BlockTerminator::Call { next, .. } => vec![(*next, false)],
        BlockTerminator::Branch {
            target,
            fallthrough,
            ..
        } => vec![(*target, false), (*fallthrough, false)],
        BlockTerminator::BranchLikely {
            target,
            fallthrough,
            ..
        } => vec![(*target, false), (*fallthrough, true)],
        BlockTerminator::ResolvedIndirect {
            targets,
            via_call: false,
        } => targets.iter().copied().map(|t| (t, false)).collect(),
        BlockTerminator::ResolvedIndirect { via_call: true, .. } => vec![(block.end_va, false)],
        BlockTerminator::Indirect { via_call: true } => vec![(block.end_va, false)],
        BlockTerminator::Return
        | BlockTerminator::Indirect { via_call: false }
        | BlockTerminator::Eret
        | BlockTerminator::Trap
        | BlockTerminator::InvalidInstruction { .. }
        | BlockTerminator::MissingDelaySlot { .. }
        | BlockTerminator::ProhibitedDelaySlot { .. }
        | BlockTerminator::RanOffEnd
        | BlockTerminator::DataFence { .. }
        | BlockTerminator::SelfReferentialBranch { .. } => Vec::new(),
    }
}

pub(super) fn block_successors(block: &BasicBlock) -> Vec<u32> {
    block_successor_edges(block)
        .into_iter()
        .map(|(successor, _)| successor)
        .collect()
}

pub(super) fn resolution_from_value(site_pc: u32, via_call: bool, value: &TrackedValue) -> IndirectResolution {
    let memory_sources: Vec<u32> = value.memory_sources.iter().copied().collect();
    let Some(targets) = value.concrete_values() else {
        return IndirectResolution {
            site_pc,
            via_call,
            state: IndirectProofState::Open,
            kind: None,
            targets: Vec::new(),
            memory_sources,
        };
    };
    let is_jump_table = memory_sources.len() > 1 && value.from_bounded_table_load;
    if value.from_static_memory && !is_jump_table {
        // Load-image bytes prove only an initial value for arbitrary mutable
        // memory. Without a dominating table bound or an exact tracked store,
        // the runtime target universe is not closed.
        return IndirectResolution {
            site_pc,
            via_call,
            state: IndirectProofState::Open,
            kind: None,
            targets: Vec::new(),
            memory_sources,
        };
    }
    let kind = if is_jump_table {
        IndirectResolutionKind::JumpTable
    } else if value.through_memory {
        IndirectResolutionKind::MemoryValueSet
    } else {
        IndirectResolutionKind::Constant
    };
    IndirectResolution {
        site_pc,
        via_call,
        state: IndirectProofState::Exhaustive,
        kind: Some(kind),
        targets: targets.iter().copied().collect(),
        memory_sources,
    }
}

/// Interprocedural `$a0..$a3` seeds, keyed by function-entry VA.
///
/// A missing entry or a `None` slot means the register starts Unknown, which
/// is byte-identical to the unseeded analysis for that entry.
pub(super) type EntryArgumentSeeds = BTreeMap<u32, [Option<TrackedValue>; 4]>;

/// Derive sound `$a0..$a3` entry seeds from certified call-boundary proofs.
///
/// A seed asserts "every runtime activation of this entry receives exactly
/// these argument values", so admission must rule out callers the analysis
/// cannot see. Three conditions, all fail-closed:
///
/// 1. The entry has at least one certified caller: a call-boundary proof
///    whose callee is `Direct` to it or whose `ResolvedIndirect` target set
///    contains it. Resolved-indirect callers are exhaustive by construction,
///    so they are known callers, not a hole.
/// 2. The entry's address is never materialized as a value: its VA does not
///    occur as an aligned word anywhere in the bank image (pointer tables),
///    and no address-ordered `lui`+`addiu`/`ori` pair in the image constructs
///    it. Without a materialized address, a still-open indirect site cannot
///    reach this entry, so the certified callers are all the callers.
///    The scan is deliberately over-broad -- a code word that merely encodes
///    the same bits also rejects -- because over-rejection only loses a seed.
///    Residual risk: a construction scheduled across a backward branch feeds
///    a still-open site; the six-game wrong==0 grading is the measured
///    firewall for that gap.
/// 3. Per register, every certified caller proves the same `Concrete` value
///    set with no blockers. Disagreement or opacity degrades that register
///    to Unknown rather than rejecting the whole entry.
pub(super) fn compute_entry_argument_seeds(
    cfg: &Cfg,
    bank_bytes: &[u8],
    va_start: u32,
    analysis_roots: &[u32],
) -> EntryArgumentSeeds {
    let boundaries =
        super::analyses::analyze_call_boundaries_from_roots(cfg, bank_bytes, va_start, analysis_roots);

    let mut callers: BTreeMap<u32, Vec<&CallBoundaryProofV1>> = BTreeMap::new();
    for call in &boundaries.calls {
        match &call.callee {
            CallBoundaryCalleeV1::Direct { target } => {
                callers.entry(*target).or_default().push(call);
            }
            CallBoundaryCalleeV1::ResolvedIndirect { targets } => {
                for target in targets {
                    callers.entry(*target).or_default().push(call);
                }
            }
        }
    }

    let root_set: BTreeSet<u32> = analysis_roots.iter().copied().collect();
    // Only candidate entries present in both `callers` and `root_set` are ever
    // queried against `materialized`. Testing membership against this sorted
    // candidate list before inserting avoids 262k+ BTreeSet insertions per 1 MiB
    // bank while producing the exact same admissibility verdict.
    let candidate_entries: Vec<u32> = callers
        .keys()
        .copied()
        .filter(|entry| root_set.contains(entry))
        .collect();
    if candidate_entries.is_empty() {
        return EntryArgumentSeeds::new();
    }

    // Condition 2: collect every candidate entry VA that is materialized in the
    // image, either as an aligned data word or by an address-ordered
    // lui/addiu|ori pair.
    let mut materialized = vec![false; candidate_entries.len()];
    let mut mark_materialized = |va: u32| {
        if let Ok(index) = candidate_entries.binary_search(&va) {
            materialized[index] = true;
        }
    };
    let mut lui_imm: [Option<u16>; 32] = [None; 32];
    for chunk_start in (0..bank_bytes.len().saturating_sub(3)).step_by(4) {
        let word = u32::from_be_bytes([
            bank_bytes[chunk_start],
            bank_bytes[chunk_start + 1],
            bank_bytes[chunk_start + 2],
            bank_bytes[chunk_start + 3],
        ]);
        mark_materialized(word);
        let op = word >> 26;
        let rs = ((word >> 21) & 0x1f) as usize;
        let rt = ((word >> 16) & 0x1f) as usize;
        let imm = (word & 0xffff) as u16;
        match op {
            0x0f => lui_imm[rt] = Some(imm), // lui
            0x09 => {
                // addiu: sign-extended low half
                if let Some(hi) = lui_imm[rs] {
                    mark_materialized(
                        ((hi as u32) << 16).wrapping_add(imm as i16 as i32 as u32),
                    );
                }
                if rt != rs {
                    lui_imm[rt] = None;
                }
            }
            0x0d => {
                // ori: zero-extended low half
                if let Some(hi) = lui_imm[rs] {
                    mark_materialized(((hi as u32) << 16) | imm as u32);
                }
                if rt != rs {
                    lui_imm[rt] = None;
                }
            }
            _ => {
                // Any other write to rt invalidates a pending lui in it. The
                // written-register decoder covers the forms that matter here.
                if let Some(written) = written_gpr(word) {
                    lui_imm[written as usize] = None;
                }
            }
        }
    }

    let mut seeds = EntryArgumentSeeds::new();
    for (entry, proofs) in callers {
        let Ok(candidate_index) = candidate_entries.binary_search(&entry) else {
            continue;
        };
        if materialized[candidate_index] {
            continue;
        }
        let mut slots: [Option<TrackedValue>; 4] = [None, None, None, None];
        for slot in 0..4u8 {
            let register = 4 + slot;
            let mut merged: Option<BTreeSet<u32>> = None;
            let mut sound = true;
            for proof in &proofs {
                // bounded-n: at most 4 argument registers ($a0..$a3).
                let Some(reg_proof) = proof.registers.iter().find(|p| p.register == register)
                else {
                    sound = false;
                    break;
                };
                if !reg_proof.blockers.is_empty() {
                    sound = false;
                    break;
                }
                let CallBoundaryValueV1::Concrete { values } = &reg_proof.value else {
                    sound = false;
                    break;
                };
                let values: BTreeSet<u32> = values.iter().copied().collect();
                match &merged {
                    None => merged = Some(values),
                    Some(existing) if *existing == values => {}
                    Some(_) => {
                        // Condition 3: cross-caller disagreement degrades the
                        // register, never joins the sets -- a join would claim
                        // a per-activation value no single caller proves.
                        sound = false;
                        break;
                    }
                }
            }
            if sound {
                if let Some(values) = merged {
                    slots[slot as usize] = Some(TrackedValue::concrete(values));
                }
            }
        }
        if slots.iter().any(Option::is_some) {
            seeds.insert(entry, slots);
        }
    }
    seeds
}

/// Run bounded forward value-set analysis over the currently reachable CFG.
/// Joins that exceed [`MAX_VALUE_SET`] become `open`; no widening guesses a
/// target. Bounds from `sltiu` + dominating `beq`/`bne` edges refine only the
/// guarded successor, so a path that bypasses the check joins back to `open`.
pub fn resolve_value_sets(cfg: &Cfg, bank_bytes: &[u8], va_start: u32) -> Vec<IndirectResolution> {
    resolve_value_sets_from_roots(cfg, bank_bytes, va_start, &cfg.proven_roots)
}

/// Like [`resolve_value_sets`], also returning the subset of indirect sites
/// whose target register on every non-widened visit was proven to hold a single
/// unchanged static word loaded directly from the returned VA (cleared by any
/// arithmetic, bitwise transform, multi-source merge, or widening).
pub(crate) fn resolve_value_sets_with_unchanged_sources(
    cfg: &Cfg,
    bank_bytes: &[u8],
    va_start: u32,
) -> (Vec<IndirectResolution>, BTreeMap<u32, u32>) {
    let seeds = compute_entry_argument_seeds(cfg, bank_bytes, va_start, &cfg.proven_roots);
    let mut unchanged_raw: BTreeMap<u32, Option<u32>> = BTreeMap::new();
    let resolutions = resolve_value_sets_from_roots_observing(
        cfg,
        bank_bytes,
        va_start,
        &cfg.proven_roots,
        None,
        None,
        None,
        None,
        None,
        Some(&mut unchanged_raw),
        &seeds,
    );
    let unchanged = unchanged_raw
        .into_iter()
        .filter_map(|(site_pc, source)| source.map(|va| (site_pc, va)))
        .collect();
    (resolutions, unchanged)
}

pub(super) fn resolve_value_sets_from_roots(
    cfg: &Cfg,
    bank_bytes: &[u8],
    va_start: u32,
    analysis_roots: &[u32],
) -> Vec<IndirectResolution> {
    resolve_value_sets_from_roots_with_mutations(cfg, bank_bytes, va_start, analysis_roots).0
}

pub(super) fn resolve_value_sets_from_roots_with_mutations(
    cfg: &Cfg,
    bank_bytes: &[u8],
    va_start: u32,
    analysis_roots: &[u32],
) -> (Vec<IndirectResolution>, BTreeSet<u32>) {
    // Interprocedural argument seeds are derived here, once, and then applied
    // to the same forward pass every other consumer already runs. Deriving
    // them inside this entry point means every caller of the resolver benefits
    // without threading a new argument through its own signature; an entry
    // that fails admission simply gets no seed, so the pass is identical to
    // the unseeded one for it.
    let seeds = compute_entry_argument_seeds(cfg, bank_bytes, va_start, analysis_roots);
    let mut mutated_concrete_addrs = BTreeSet::new();
    let resolutions = resolve_value_sets_from_roots_observing(
        cfg,
        bank_bytes,
        va_start,
        analysis_roots,
        None,
        None,
        None,
        None,
        Some(&mut mutated_concrete_addrs),
        None,
        &seeds,
    );
    (resolutions, mutated_concrete_addrs)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_value_sets_from_roots_observing(
    cfg: &Cfg,
    bank_bytes: &[u8],
    va_start: u32,
    analysis_roots: &[u32],
    mut stores: Option<&mut BTreeMap<u32, BTreeSet<RawWordStoreObservation>>>,
    mut status_writes: Option<&mut BTreeMap<u32, BTreeSet<RawCop0StatusObservation>>>,
    mut tlb_transfers: Option<&mut BTreeMap<u32, Vec<RawTlbTransferObservation>>>,
    mut call_boundaries: Option<(
        &[u8],
        &mut BTreeMap<u32, BTreeSet<RawCallBoundaryObservation>>,
    )>,
    mutated_concrete_addrs: Option<&mut BTreeSet<u32>>,
    mut unchanged_indirect_sources: Option<&mut BTreeMap<u32, Option<u32>>>,
    entry_seeds: &EntryArgumentSeeds,
) -> Vec<IndirectResolution> {
    // Index CFG blocks by dense slot so worklist lookups, incoming states, and
    // visit counts use O(1) Vec indexing instead of repeated BTreeMap lookups.
    let mut sorted_blocks: Vec<(u32, usize)> = cfg
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| (block.start_va, index))
        .collect();
    sorted_blocks.sort_unstable_by_key(|&(start_va, _)| start_va);
    let lookup_block = |va: u32| -> Option<usize> {
        sorted_blocks
            .binary_search_by_key(&va, |&(start_va, _)| start_va)
            .ok()
            .map(|pos| sorted_blocks[pos].1)
    };
    let delay_alias_map: BTreeMap<u32, (u32, Option<u32>)> = cfg
        .plain_delay_entry_aliases
        .iter()
        .map(|alias| {
            let word = read_static_word(bank_bytes, va_start, alias.entry_va);
            (alias.entry_va, (alias.continuation_va, word))
        })
        .collect();
    let mut incoming: Vec<Option<AnalysisState>> = vec![None; cfg.blocks.len()];
    let mut worklist = VecDeque::new();
    let mut local_mutated: BTreeSet<u32> = BTreeSet::new();
    let mut static_readers: BTreeMap<u32, BTreeSet<usize>> = BTreeMap::new();
    let mut block_newly_mutated: Vec<u32> = Vec::new();
    let mut block_static_reads: Vec<u32> = Vec::new();
    for &root in analysis_roots {
        let mut root_state = AnalysisState::at_root(root);
        // Interprocedural admission happened in compute_entry_argument_seeds;
        // an absent entry leaves every argument register Unknown, identical
        // to the historical unseeded analysis.
        if let Some(slots) = entry_seeds.get(&root) {
            for (index, slot) in slots.iter().enumerate() {
                if let Some(value) = slot {
                    root_state.set_register(4 + index as u8, value.clone());
                }
            }
        }
        let target_idx = if let Some(root_idx) = lookup_block(root) {
            root_idx
        } else if let Some(&(continuation_va, delay_word)) = delay_alias_map.get(&root) {
            let Some(cont_idx) = lookup_block(continuation_va) else {
                continue;
            };
            if let Some(word) = delay_word {
                let mut tracker = StaticMemoryTracker {
                    mutated: &mut local_mutated,
                    newly_mutated: None,
                    static_reads: None,
                };
                execute_instruction(
                    &mut root_state,
                    root,
                    word,
                    bank_bytes,
                    va_start,
                    Some(&mut tracker),
                    None,
                );
            }
            cont_idx
        } else {
            continue;
        };
        let changed = match &mut incoming[target_idx] {
            Some(existing) => existing.join_in_place(&root_state),
            slot @ None => {
                *slot = Some(root_state);
                true
            }
        };
        if changed {
            worklist.push_back(target_idx);
        }
    }

    let mut resolutions: BTreeMap<u32, IndirectResolution> = BTreeMap::new();
    let mut visits: Vec<usize> = vec![0; cfg.blocks.len()];
    let mut last_state: Vec<Option<AnalysisState>> = vec![None; cfg.blocks.len()];
    let mut words: Vec<(u32, u32)> = Vec::new();
    while let Some(block_idx) = worklist.pop_front() {
        let block = &cfg.blocks[block_idx];
        let Some(mut state) = incoming[block_idx].clone() else {
            continue;
        };
        words.clear();
        {
            let mut pc = block.start_va;
            while pc < block.end_va {
                let Some(offset) = pc.checked_sub(va_start).map(|offset| offset as usize) else {
                    break;
                };
                let Some(bytes) = bank_bytes.get(offset..offset.saturating_add(4)) else {
                    break;
                };
                words.push((pc, u32::from_be_bytes(bytes.try_into().unwrap())));
                pc = pc.wrapping_add(4);
            }
        }
        visits[block_idx] += 1;
        let mut widened_visit = false;
        if visits[block_idx] > MAX_BLOCK_REVISITS {
            let mut widened = if visits[block_idx] <= MAX_BLOCK_REVISITS + 8 {
                if let Some(prev) = &last_state[block_idx] {
                    state.widened_changed_registers_preserving_tlb(prev)
                } else {
                    state.widened_preserving_tlb()
                }
            } else {
                state.widened_preserving_tlb()
            };
            if words.iter().any(|(_, word)| {
                *word >> 26 == 0x10
                    && matches!(
                        decode(*word),
                        Instruction::Mtc0 {
                            cop0d: 0 | 2 | 3 | 5 | 10,
                            ..
                        } | Instruction::Dmtc0 {
                            cop0d: 0 | 2 | 3 | 5 | 10,
                            ..
                        } | Instruction::Tlbwi
                            | Instruction::Tlbwr
                            | Instruction::Tlbp
                            | Instruction::Tlbr
                    )
            }) {
                widened.staged_tlb = None;
                widened.proven_tlb_entries.clear();
                widened.tlb_blocker_flags |= TLB_BLOCKER_REVISIT_WIDENED;
            }
            if last_state[block_idx].as_ref() == Some(&widened) {
                incoming[block_idx] = Some(widened);
                continue;
            }
            incoming[block_idx] = Some(widened.clone());
            state = widened;
            widened_visit = true;
        }
        last_state[block_idx] = Some(state.clone());
        let transfer_pc = block.end_va.checked_sub(8);
        let delay_pc = block.end_va.checked_sub(4);
        let mut before_delay = None;
        let mut pending_tlb_transfer = None;
        // Only `Branch`/`BranchLikely` and annulling `UntakenBranch { likely: true, .. }`
        // terminators consult `before_delay` (the threaded branch bound and the
        // likely-annulment rewrite); every other terminator shape would clone
        // the state for nothing.
        let reads_pre_delay = matches!(
            block.terminator,
            BlockTerminator::Branch { .. }
                | BlockTerminator::BranchLikely { .. }
                | BlockTerminator::UntakenBranch { likely: true, .. }
        );
        for &(pc, word) in &words {
            if reads_pre_delay && Some(pc) == delay_pc {
                before_delay = Some(state.clone());
            }
            if Some(pc) == transfer_pc {
                // Always meet widened visits into existing resolutions so an
                // earlier pre-widening exhaustive proof is demoted to Open if
                // widening exposes new/unknown targets. A first observation
                // made only on a widened visit stays Open.
                if let BlockTerminator::Indirect { via_call }
                | BlockTerminator::ResolvedIndirect { via_call, .. } = &block.terminator
                {
                    let register = ((word >> 21) & 0x1f) as usize;
                    if let Some(unchanged_map) = unchanged_indirect_sources.as_deref_mut() {
                        let observed = if widened_visit {
                            None
                        } else {
                            state.registers[register].unchanged_static_word_source
                        };
                        unchanged_map
                            .entry(pc)
                            .and_modify(|existing| {
                                if *existing != observed {
                                    *existing = None;
                                }
                            })
                            .or_insert(observed);
                    }
                    let candidate =
                        resolution_from_value(pc, *via_call, &state.registers[register]);
                    pending_tlb_transfer = Some(candidate.clone());
                    resolutions
                        .entry(pc)
                        .and_modify(|existing| {
                            if *existing != candidate {
                                existing.state = IndirectProofState::Open;
                                existing.kind = None;
                                existing.targets.clear();
                            }
                        })
                        .or_insert_with(|| {
                            if widened_visit {
                                IndirectResolution {
                                    site_pc: pc,
                                    via_call: *via_call,
                                    state: IndirectProofState::Open,
                                    kind: None,
                                    targets: Vec::new(),
                                    memory_sources: candidate.memory_sources.clone(),
                                }
                            } else {
                                candidate
                            }
                        });
                }
            }
            if word >> 26 == 0x2b {
                if let Some(stores) = stores.as_deref_mut() {
                    let base = ((word >> 21) & 0x1f) as usize;
                    let value_register = ((word >> 16) & 0x1f) as usize;
                    let immediate = (word & 0xffff) as i16 as i32;
                    let address = state.registers[base].add_immediate(immediate);
                    stores
                        .entry(pc)
                        .or_default()
                        .insert(RawWordStoreObservation {
                            addresses: concrete_values(&address),
                            values: concrete_values(&state.registers[value_register]),
                            unchanged_static_word_source: state.registers[value_register]
                                .unchanged_static_word_source,
                            widened: widened_visit,
                        });
                }
            }
            if status_writes.is_some()
                && word >> 26 == 0x10
                && matches!(
                    decode(word),
                    Instruction::Mtc0 { cop0d: 12, .. } | Instruction::Dmtc0 { cop0d: 12, .. }
                )
            {
                if let Some(status_writes) = status_writes.as_deref_mut() {
                    let source_register = ((word >> 16) & 0x1f) as usize;
                    let value = &state.registers[source_register];
                    status_writes
                        .entry(pc)
                        .or_default()
                        .insert(RawCop0StatusObservation {
                            values: concrete_values(value),
                            known_zero: value.known_zero,
                            known_one: value.known_one,
                            memory_sources: value.memory_sources.iter().copied().collect(),
                            from_static_memory: value.from_static_memory,
                            widened: widened_visit,
                        });
                }
            }
            block_newly_mutated.clear();
            block_static_reads.clear();
            {
                let mut tracker = StaticMemoryTracker {
                    mutated: &mut local_mutated,
                    newly_mutated: Some(&mut block_newly_mutated),
                    static_reads: Some(&mut block_static_reads),
                };
                execute_instruction(
                    &mut state,
                    pc,
                    word,
                    bank_bytes,
                    va_start,
                    Some(&mut tracker),
                    None,
                );
            }
            for &read_addr in &block_static_reads {
                static_readers.entry(read_addr).or_default().insert(block_idx);
            }
            for &new_addr in &block_newly_mutated {
                if let Some(readers) = static_readers.remove(&new_addr) {
                    for reader_idx in readers {
                        last_state[reader_idx] = None;
                        worklist.push_back(reader_idx);
                    }
                }
            }
        }

        if let (Some(candidate), Some(tlb_transfers)) =
            (pending_tlb_transfer, tlb_transfers.as_deref_mut())
        {
            let unknown_entry = TrackedValue::unknown();
            let entry_hi = state
                .staged_tlb
                .as_deref()
                .map_or(&unknown_entry, |slots| &slots[4]);
            let mut blockers = state.materialize_tlb_blockers();
            let entry_hi_at_transfer = entry_hi.concrete_values().and_then(|values| {
                values
                    .single()
                    .filter(|_| !entry_hi.from_static_memory)
                    .map(|value| u64::from(*value))
            });
            if entry_hi_at_transfer.is_none() {
                if entry_hi.from_static_memory {
                    blockers.insert(TlbTransferBlockerV1::MutableStaticMemorySource {
                        cop0d: 10,
                        addresses: entry_hi.memory_sources.iter().copied().collect(),
                    });
                } else {
                    blockers.insert(TlbTransferBlockerV1::TlbSetupOpen { cop0d: 10 });
                }
            }
            tlb_transfers
                .entry(candidate.site_pc)
                .or_default()
                .push(RawTlbTransferObservation {
                    target: candidate,
                    entry_hi_at_transfer,
                    active_writes: state.proven_tlb_entries.values().cloned().collect(),
                    blockers: blockers.into_iter().collect(),
                    widened: widened_visit,
                });
        }

        // The branch tests `$pred` before its delay slot runs, so the bound is
        // read from the pre-delay register file. Falling back to the word-local
        // scan keeps behavior for any branch shape the threaded reader declines.
        let bound = before_delay
            .as_ref()
            .and_then(|pre| threaded_branch_bound(pre, &words, &block.terminator))
            .or_else(|| branch_bound(&words, &block.terminator));
        let nonneg = branch_nonneg_refinement(&words, &block.terminator);
        let zero_guard = branch_zero_refinement(&words, &block.terminator);

        let is_call = matches!(
            block.terminator,
            BlockTerminator::Call { .. }
                | BlockTerminator::Indirect { via_call: true }
                | BlockTerminator::ResolvedIndirect { via_call: true, .. }
        );
        if is_call {
            if let Some((requested_registers, observations)) = call_boundaries.as_mut() {
                let registers = requested_registers
                    .iter()
                    .copied()
                    .map(|register| {
                        let value = &state.registers[register as usize];
                        RawCallRegisterObservation {
                            register,
                            value: value.value.clone(),
                            memory_sources: value.memory_sources.iter().copied().collect(),
                            through_memory: value.through_memory,
                            from_static_memory: value.from_static_memory,
                        }
                    })
                    .collect();
                observations
                    .entry(transfer_pc.expect("call block includes control and delay words"))
                    .or_default()
                    .insert(RawCallBoundaryObservation {
                        registers,
                        widened: widened_visit,
                    });
            }
            state.clobber_callers();
        }
        for (successor, annuls_delay_slot) in block_successor_edges(block) {
            block_newly_mutated.clear();
            block_static_reads.clear();
            let clobbers_callers = matches!(
                block.terminator,
                BlockTerminator::Branch {
                    fallthrough,
                    link: true,
                    ..
                } | BlockTerminator::BranchLikely {
                    fallthrough,
                    link: true,
                    ..
                } if successor == fallthrough
            );
            let refined = {
                let mut tracker = StaticMemoryTracker {
                    mutated: &mut local_mutated,
                    newly_mutated: Some(&mut block_newly_mutated),
                    static_reads: Some(&mut block_static_reads),
                };
                match apply_branch_edge_transfer(
                    before_delay.as_ref(),
                    &state,
                    &words,
                    successor,
                    annuls_delay_slot,
                    clobbers_callers,
                    bound,
                    nonneg,
                    zero_guard,
                    bank_bytes,
                    va_start,
                    Some(&mut tracker),
                    None,
                ) {
                    BranchEdgeTransfer::Carry => None,
                    BranchEdgeTransfer::Refined(edge_state) => Some(edge_state),
                    BranchEdgeTransfer::Infeasible => continue,
                }
            };
            let (succ_idx, alias_state) = if let Some(succ_idx) = lookup_block(successor) {
                (succ_idx, None)
            } else if let Some(&(continuation_va, delay_word)) = delay_alias_map.get(&successor) {
                let Some(cont_idx) = lookup_block(continuation_va) else {
                    continue;
                };
                let mut aliased = refined.as_ref().unwrap_or(&state).clone();
                if let Some(word) = delay_word {
                    let mut tracker = StaticMemoryTracker {
                        mutated: &mut local_mutated,
                        newly_mutated: Some(&mut block_newly_mutated),
                        static_reads: Some(&mut block_static_reads),
                    };
                    execute_instruction(
                        &mut aliased,
                        successor,
                        word,
                        bank_bytes,
                        va_start,
                        Some(&mut tracker),
                        None,
                    );
                }
                (cont_idx, Some(aliased))
            } else {
                continue;
            };
            for &read_addr in &block_static_reads {
                static_readers.entry(read_addr).or_default().insert(block_idx);
            }
            for &new_addr in &block_newly_mutated {
                if let Some(readers) = static_readers.remove(&new_addr) {
                    for reader_idx in readers {
                        last_state[reader_idx] = None;
                        worklist.push_back(reader_idx);
                    }
                }
            }
            let outgoing: &AnalysisState = alias_state
                .as_ref()
                .or(refined.as_ref())
                .unwrap_or(&state);
            let changed = match &mut incoming[succ_idx] {
                Some(existing) => existing.join_in_place(outgoing),
                slot @ None => {
                    *slot = Some(outgoing.clone());
                    true
                }
            };
            if changed {
                worklist.push_back(succ_idx);
            }
        }
    }

    if let Some(out) = mutated_concrete_addrs {
        out.extend(local_mutated);
    }

    for site in &cfg.indirect_sites {
        resolutions.entry(site.pc).or_insert(IndirectResolution {
            site_pc: site.pc,
            via_call: site.via_call,
            state: IndirectProofState::Open,
            kind: None,
            targets: Vec::new(),
            memory_sources: Vec::new(),
        });
    }
    resolutions.into_values().collect()
}

pub(super) fn concrete_values(value: &TrackedValue) -> Option<Vec<u32>> {
    value
        .concrete_values()
        .map(|values| values.iter().copied().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::MAX_VALUE_SET;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    fn set(values: impl IntoIterator<Item = u32>) -> SmallSortedSet<u32> {
        SmallSortedSet::from_iter_unbounded(values)
    }

    #[test]
    fn small_sorted_set_matches_btree_set_equality_and_ordering() {
        let mut cases: Vec<Vec<u32>> = vec![
            vec![],
            vec![0],
            vec![7],
            vec![1, 2, 3],
            vec![3, 1, 2],
            vec![0, 255],
            (0..64).collect(),
            (0..256).collect(),
        ];
        // Deterministic pseudo-random subsets of 0..16 exercise the
        // Empty/One/Many transitions and every union/intersect branch.
        let mut seed = 0x9e37_79b9u32;
        for _ in 0..64 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let mask = seed & 0xffff;
            cases.push(
                (0..16u32)
                    .filter(|value| mask & (1 << *value) != 0)
                    .collect(),
            );
        }
        for left in &cases {
            for right in &cases {
                let left = set(left.clone());
                let right = set(right.clone());
                let left_set: BTreeSet<u32> = left.iter().copied().collect();
                let right_set: BTreeSet<u32> = right.iter().copied().collect();
                assert_eq!(left.as_slice(), left_set.iter().copied().collect::<Vec<_>>());
                assert_eq!(left == right, left_set == right_set);
                assert_eq!(left.cmp(&right), left_set.cmp(&right_set));
                assert_eq!(
                    left.union(&right).as_slice(),
                    left_set.union(&right_set).copied().collect::<Vec<_>>(),
                );
                assert_eq!(
                    left.intersect_sorted(&right).as_slice(),
                    left_set
                        .intersection(&right_set)
                        .copied()
                        .collect::<Vec<_>>(),
                );
            }
        }
    }

    #[test]
    fn small_sorted_set_variant_transitions_and_accessors() {
        assert!(matches!(set(Vec::new()), SmallSortedSet::Empty));
        assert!(matches!(set([9u32]), SmallSortedSet::One(9)));
        // Duplicates collapse before the variant is chosen.
        assert!(matches!(set([9u32, 9]), SmallSortedSet::One(9)));
        assert!(matches!(set([9u32, 9, 9]), SmallSortedSet::One(9)));
        assert_eq!(set([2u32, 1, 2, 1]).as_slice(), &[1, 2]);
        assert!(matches!(set([2u32, 1, 2, 1]), SmallSortedSet::Many(_)));
        assert!(matches!(set([1u32, 3, 2]), SmallSortedSet::Many(_)));

        let mut many = set([3u32, 1, 2]);
        assert_eq!(many.as_slice(), &[1, 2, 3]);
        many.extend([4u32, 2, 5]);
        assert_eq!(many.as_slice(), &[1, 2, 3, 4, 5]);
        assert_eq!(many.first(), Some(&1));
        assert_eq!(many.single(), None);
        many.clear();
        assert!(matches!(many, SmallSortedSet::Empty));
        assert!(many.is_empty());

        let mut one = set([5u32]);
        one.extend(Vec::<u32>::new());
        assert_eq!(one, set([5u32]));
        assert_eq!(set([5u32]).single(), Some(&5));
        assert_eq!(SmallSortedSet::<u32>::Empty.single(), None);
        assert_eq!(SmallSortedSet::<u32>::Empty.first(), None);
        assert!(SmallSortedSet::<u32>::Empty.is_empty());
        assert_eq!(SmallSortedSet::<u32>::One(4).len(), 1);
        assert_eq!(
            SmallSortedSet::<u32>::Many(Arc::from(vec![1u32, 2])).len(),
            2
        );
        assert_eq!(SmallSortedSet::from_one(6u32), set([6u32]));
    }

    #[test]
    fn union_bounded_respects_the_max_value_set_boundary_exactly() {
        let left = SmallSortedSet::from_iter_bounded(0..128u32, MAX_VALUE_SET).unwrap();
        let disjoint = SmallSortedSet::from_iter_bounded(128..256u32, MAX_VALUE_SET).unwrap();
        let union = left.union_bounded(&disjoint, MAX_VALUE_SET).unwrap();
        assert_eq!(union.len(), MAX_VALUE_SET);
        assert_eq!(union.as_slice().first(), Some(&0));
        assert_eq!(union.as_slice().last(), Some(&255));

        // One element past the boundary overflows to `None`.
        let overlapping =
            SmallSortedSet::from_iter_bounded(128..=256u32, MAX_VALUE_SET).unwrap();
        assert!(left.union_bounded(&overlapping, MAX_VALUE_SET).is_none());

        // Construction itself is bounded.
        assert!(
            SmallSortedSet::from_iter_bounded(0..=MAX_VALUE_SET as u32, MAX_VALUE_SET).is_none()
        );
        assert!(
            SmallSortedSet::from_iter_bounded(0..MAX_VALUE_SET as u32, MAX_VALUE_SET).is_some()
        );
    }

    #[test]
    fn union_fast_paths_match_btree_set_union() {
        let empty = set(Vec::new());
        let one = set([4u32]);
        let many = set([1u32, 5]);
        assert_eq!(empty.union(&one), one);
        assert_eq!(one.union(&empty), one);
        assert_eq!(one.union(&one), one);
        assert_eq!(many.union(&many), many);
        assert_eq!(empty.union(&empty), empty);
        assert_eq!(one.union(&many).as_slice(), &[1, 4, 5]);
        assert_eq!(many.union(&one).as_slice(), &[1, 4, 5]);
    }

    #[test]
    fn tracked_value_join_is_idempotent_and_preserves_unknown_reset() {
        let constant = TrackedValue::constant(0x8000_0400);
        assert!(matches!(
            constant.value,
            AbstractValue::Concrete(SmallSortedSet::One(_))
        ));
        assert_eq!(constant.join(&constant), constant);

        let concrete = TrackedValue::concrete([1u32, 2, 3]);
        assert_eq!(concrete.join(&concrete), concrete);

        let stack = TrackedValue::stack(0x8000_0000, -8);
        assert!(matches!(
            stack.value,
            AbstractValue::Stack {
                offsets: SmallSortedSet::One(_),
                ..
            }
        ));
        assert_eq!(stack.join(&stack), stack);

        // A join overflowing MAX_VALUE_SET still degrades to Unknown.
        let left = TrackedValue::concrete((0..128u32).collect::<Vec<_>>());
        let right = TrackedValue::concrete((128..=256u32).collect::<Vec<_>>());
        assert_eq!(left.join(&right).value, AbstractValue::Unknown);

        // An Unknown value carrying provenance flags must lose them on join:
        // the flag reset applies exactly as before the fast-path clone.
        let mut flagged = TrackedValue::unknown();
        flagged.through_memory = true;
        let joined = flagged.join(&flagged);
        assert!(!joined.through_memory);
        assert_eq!(joined, TrackedValue::unknown());
    }
}
