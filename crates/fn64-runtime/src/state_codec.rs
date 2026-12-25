//! Canonical little-endian byte codec for save-state payloads.
//!
//! [`state_struct!`](crate::state_struct), [`state_enum!`](crate::state_enum)
//! and [`state_owner!`](crate::state_owner) destructure without `..`, so a
//! new machine field does not compile until someone decides whether a save
//! state carries it.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;
use std::num::NonZeroU64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StateDecodeError {
    #[error("save-state payload ends inside a value")]
    Truncated,
    #[error("save-state payload has {0} bytes after its last value")]
    TrailingBytes(usize),
    #[error("save-state payload holds {value:#x}, which is not a valid {what}")]
    InvalidValue { what: &'static str, value: u64 },
}

pub struct StateReader<'a> {
    bytes: &'a [u8],
}

impl<'a> StateReader<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8], StateDecodeError> {
        let (head, tail) = self
            .bytes
            .split_at_checked(len)
            .ok_or(StateDecodeError::Truncated)?;
        self.bytes = tail;
        Ok(head)
    }

    pub fn finish(self) -> Result<(), StateDecodeError> {
        match self.bytes.len() {
            0 => Ok(()),
            extra => Err(StateDecodeError::TrailingBytes(extra)),
        }
    }

    /// A count of elements that each occupy at least one byte, so a corrupt
    /// length cannot request more memory than the payload could describe.
    fn count(&mut self) -> Result<usize, StateDecodeError> {
        let count = usize::decode(self)?;
        if count > self.bytes.len() {
            return Err(StateDecodeError::Truncated);
        }
        Ok(count)
    }
}

pub trait StateCodec: Sized {
    fn encode(&self, out: &mut Vec<u8>);
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError>;
    /// Append what `encode` writes, in order, with every nested type spelled
    /// out. A save format pins this text, so a hand-written codec whose bytes
    /// change must say something else here.
    fn shape(out: &mut String);
}

/// The whole encoding of `T` as text. Two builds that agree on it agree on
/// every byte position, tag and field name.
pub fn state_shape<T: StateCodec>() -> String {
    let mut out = String::new();
    T::shape(&mut out);
    out
}

/// The shape of a field that `find` reaches, for the macros, which know a
/// field's name but not its type.
#[doc(hidden)]
pub fn field_shape<S, T: StateCodec>(
    name: &str,
    _find: impl Fn(&S) -> Option<&T>,
    out: &mut String,
) {
    out.push_str(name);
    out.push(':');
    T::shape(out);
    out.push(',');
}

/// Write `open`, each shape with commas between, and `close`.
fn shape_list(out: &mut String, open: &str, shapes: &[fn(&mut String)], close: &str) {
    out.push_str(open);
    for shape in shapes {
        shape(out);
        out.push(',');
    }
    out.push_str(close);
}

pub fn encode_state(value: &impl StateCodec) -> Vec<u8> {
    let mut out = Vec::new();
    value.encode(&mut out);
    out
}

pub fn decode_state<T: StateCodec>(bytes: &[u8]) -> Result<T, StateDecodeError> {
    let mut input = StateReader::new(bytes);
    let value = T::decode(&mut input)?;
    input.finish()?;
    Ok(value)
}

macro_rules! integer_codec {
    ($($ty:ty),*) => {$(
        impl StateCodec for $ty {
            fn encode(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
                let bytes = input.take(size_of::<Self>())?;
                Ok(Self::from_le_bytes(bytes.try_into().expect("exact integer width")))
            }
            fn shape(out: &mut String) {
                out.push_str(stringify!($ty));
            }
        }
    )*};
}
integer_codec!(u8, u16, u32, u64, i8, i16, i32, i64);

impl StateCodec for usize {
    fn encode(&self, out: &mut Vec<u8>) {
        (*self as u64).encode(out);
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        let value = u64::decode(input)?;
        Self::try_from(value).map_err(|_| StateDecodeError::InvalidValue { what: "size", value })
    }
    fn shape(out: &mut String) {
        out.push_str("size");
    }
}

impl StateCodec for bool {
    fn encode(&self, out: &mut Vec<u8>) {
        out.push(u8::from(*self));
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        match u8::decode(input)? {
            0 => Ok(false),
            1 => Ok(true),
            value => Err(StateDecodeError::InvalidValue {
                what: "boolean",
                value: u64::from(value),
            }),
        }
    }
    fn shape(out: &mut String) {
        out.push_str("bool");
    }
}

impl StateCodec for f32 {
    fn encode(&self, out: &mut Vec<u8>) {
        self.to_bits().encode(out);
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        u32::decode(input).map(Self::from_bits)
    }
    fn shape(out: &mut String) {
        out.push_str("f32");
    }
}

impl StateCodec for NonZeroU64 {
    fn encode(&self, out: &mut Vec<u8>) {
        self.get().encode(out);
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        Self::new(u64::decode(input)?).ok_or(StateDecodeError::InvalidValue {
            what: "nonzero integer",
            value: 0,
        })
    }
    fn shape(out: &mut String) {
        out.push_str("nonzero u64");
    }
}

impl<T: StateCodec> StateCodec for Option<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        self.is_some().encode(out);
        if let Some(value) = self {
            value.encode(out);
        }
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        bool::decode(input)?.then(|| T::decode(input)).transpose()
    }
    fn shape(out: &mut String) {
        shape_list(out, "option<", &[T::shape], ">");
    }
}

impl<T: StateCodec, const N: usize> StateCodec for [T; N] {
    fn encode(&self, out: &mut Vec<u8>) {
        self.iter().for_each(|value| value.encode(out));
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        let values = (0..N)
            .map(|_| T::decode(input))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(values
            .try_into()
            .unwrap_or_else(|_| unreachable!("decoded exactly N values")))
    }
    fn shape(out: &mut String) {
        shape_list(out, "[", &[T::shape], &format!("{N}]"));
    }
}

impl<T: StateCodec> StateCodec for Box<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        (**self).encode(out);
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        T::decode(input).map(Self::new)
    }
    fn shape(out: &mut String) {
        T::shape(out);
    }
}

impl<T: StateCodec> StateCodec for Vec<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        self.len().encode(out);
        self.iter().for_each(|value| value.encode(out));
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        let count = input.count()?;
        (0..count).map(|_| T::decode(input)).collect()
    }
    fn shape(out: &mut String) {
        shape_list(out, "list<", &[T::shape], ">");
    }
}

/// A long byte string, copied whole rather than byte by byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateBytes(pub Vec<u8>);

impl StateCodec for StateBytes {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.len().encode(out);
        out.extend_from_slice(&self.0);
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        let len = input.count()?;
        input.take(len).map(|bytes| Self(bytes.to_vec()))
    }
    fn shape(out: &mut String) {
        Vec::<u8>::shape(out);
    }
}

impl<T: StateCodec> StateCodec for VecDeque<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        self.len().encode(out);
        self.iter().for_each(|value| value.encode(out));
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        Vec::decode(input).map(Self::from)
    }
    fn shape(out: &mut String) {
        Vec::<T>::shape(out);
    }
}

impl<A: StateCodec, B: StateCodec> StateCodec for (A, B) {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
        self.1.encode(out);
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        Ok((A::decode(input)?, B::decode(input)?))
    }
    fn shape(out: &mut String) {
        shape_list(out, "(", &[A::shape, B::shape], ")");
    }
}

impl<A: StateCodec, B: StateCodec, C: StateCodec> StateCodec for (A, B, C) {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
        self.1.encode(out);
        self.2.encode(out);
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        Ok((A::decode(input)?, B::decode(input)?, C::decode(input)?))
    }
    fn shape(out: &mut String) {
        shape_list(out, "(", &[A::shape, B::shape, C::shape], ")");
    }
}

impl<K: StateCodec + Ord, V: StateCodec> StateCodec for BTreeMap<K, V> {
    fn encode(&self, out: &mut Vec<u8>) {
        self.len().encode(out);
        for (key, value) in self {
            key.encode(out);
            value.encode(out);
        }
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        let count = input.count()?;
        (0..count).map(|_| <(K, V)>::decode(input)).collect()
    }
    fn shape(out: &mut String) {
        shape_list(out, "map<", &[K::shape, V::shape], ">");
    }
}

impl<K: StateCodec + Ord + Hash, V: StateCodec> StateCodec for HashMap<K, V> {
    fn encode(&self, out: &mut Vec<u8>) {
        let sorted: BTreeMap<&K, &V> = self.iter().collect();
        sorted.len().encode(out);
        for (key, value) in sorted {
            key.encode(out);
            value.encode(out);
        }
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        BTreeMap::decode(input).map(|map| map.into_iter().collect())
    }
    fn shape(out: &mut String) {
        BTreeMap::<K, V>::shape(out);
    }
}

/// Implement [`StateCodec`] for a struct whose every field is saved.
/// Tuple structs name their fields by index: `state_struct!(Cycles { 0 });`.
#[macro_export]
macro_rules! state_struct {
    ($ty:ty { $($field:tt),* $(,)? }) => {
        impl $crate::state_codec::StateCodec for $ty {
            fn encode(&self, out: &mut Vec<u8>) {
                // Exhaustive: an unlisted field fails to compile in `decode`.
                $($crate::state_codec::StateCodec::encode(&self.$field, out);)*
            }
            fn decode(
                input: &mut $crate::state_codec::StateReader<'_>,
            ) -> Result<Self, $crate::state_codec::StateDecodeError> {
                Ok(Self { $($field: $crate::state_codec::StateCodec::decode(input)?),* })
            }
            fn shape(out: &mut String) {
                out.push_str(concat!(stringify!($ty), "{"));
                $($crate::state_codec::field_shape(
                    stringify!($field),
                    |state: &Self| Some(&state.$field),
                    out,
                );)*
                out.push('}');
            }
        }
    };
}

/// Implement [`StateCodec`] for an enum: one byte of tag, then the variant's
/// fields in the listed order. Tags are wire format; never reuse one.
#[macro_export]
macro_rules! state_enum {
    ($ty:ty { $($tag:literal => $variant:ident $( { $($field:tt $bind:ident),* $(,)? } )?),* $(,)? }) => {
        impl $crate::state_codec::StateCodec for $ty {
            fn encode(&self, out: &mut Vec<u8>) {
                match self {
                    $(Self::$variant { $($($field: $bind),*)? } => {
                        out.push($tag);
                        $($($crate::state_codec::StateCodec::encode($bind, out);)*)?
                    })*
                }
            }
            fn decode(
                input: &mut $crate::state_codec::StateReader<'_>,
            ) -> Result<Self, $crate::state_codec::StateDecodeError> {
                match <u8 as $crate::state_codec::StateCodec>::decode(input)? {
                    $($tag => Ok(Self::$variant {
                        $($($field: $crate::state_codec::StateCodec::decode(input)?),*)?
                    }),)*
                    value => Err($crate::state_codec::StateDecodeError::InvalidValue {
                        what: stringify!($ty),
                        value: u64::from(value),
                    }),
                }
            }
            fn shape(out: &mut String) {
                out.push_str(concat!(stringify!($ty), "{"));
                $(
                    out.push_str(concat!($tag, "=>", stringify!($variant), "{"));
                    $($($crate::state_codec::field_shape(
                        stringify!($field),
                        #[allow(unreachable_patterns)]
                        |state: &Self| match state {
                            Self::$variant { $field: found, .. } => Some(found),
                            _ => None,
                        },
                        out,
                    );)*)?
                    out.push_str("},");
                )*
                out.push('}');
            }
        }
    };
}

/// Declare the saved half of a live owner: `$state` holds the `saved` fields,
/// `capture` clones them out, and `apply` writes them back, leaving every
/// `kept` field (host policy, diagnostics, separately saved parts) alone.
#[macro_export]
macro_rules! state_owner {
    (
        $(#[$meta:meta])*
        $vis:vis struct $state:ident for [$($generics:tt)*] $owner:ident $(<$($arg:ident),*>)?
        {
            saved { $($field:ident : $ty:ty),* $(,)? }
            kept { $($kept:ident),* $(,)? }
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone)]
        $vis struct $state { $($field: $ty),* }

        impl $state {
            $vis fn capture<$($generics)*>(owner: &$owner $(<$($arg),*>)?) -> Self {
                let $owner { $($field,)* $($kept: _),* } = owner;
                Self { $($field: $field.clone()),* }
            }

            $vis fn apply<$($generics)*>(self, owner: &mut $owner $(<$($arg),*>)?) {
                let Self { $($field),* } = self;
                $(owner.$field = $field;)*
            }
        }

        $crate::state_struct!($state { $($field),* });
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    enum Shape {
        Unit,
        Tuple(u32, bool),
        Named { at: u64 },
    }
    state_enum!(Shape { 0 => Unit, 1 => Tuple { 0 a, 1 b }, 2 => Named { at at } });

    #[test]
    fn values_round_trip_and_hash_maps_encode_in_key_order() {
        let value = (
            vec![Shape::Unit, Shape::Tuple(7, true), Shape::Named { at: 9 }],
            HashMap::from([(3u32, [1u8, 2]), (1, [3, 4])]),
            Some(-1i32),
        );
        let bytes = encode_state(&value);
        assert_eq!(decode_state::<(Vec<Shape>, HashMap<u32, [u8; 2]>, Option<i32>)>(&bytes), Ok(value));
        assert_eq!(
            encode_state(&HashMap::from([(3u32, 0u8), (1, 0)])),
            encode_state(&BTreeMap::from([(1u32, 0u8), (3, 0)])),
        );
    }

    #[test]
    fn a_shape_spells_out_every_tag_field_and_nested_type() {
        struct Outer {
            shapes: Vec<Shape>,
            pair: [(u8, bool); 2],
        }
        state_struct!(Outer { shapes, pair });
        assert_eq!(
            state_shape::<Outer>(),
            "Outer{shapes:list<Shape{0=>Unit{},1=>Tuple{0:u32,1:bool,},2=>Named{at:u64,},},>,\
             pair:[(u8,bool,),2],}"
        );
    }

    #[test]
    fn every_truncation_and_trailing_byte_is_a_typed_error() {
        let bytes = encode_state(&(vec![1u32, 2], Shape::Tuple(1, false)));
        for len in 0..bytes.len() {
            assert!(decode_state::<(Vec<u32>, Shape)>(&bytes[..len]).is_err());
        }
        let mut long = bytes;
        long.push(0);
        assert_eq!(
            decode_state::<(Vec<u32>, Shape)>(&long),
            Err(StateDecodeError::TrailingBytes(1))
        );
        assert!(matches!(
            decode_state::<Shape>(&[9]),
            Err(StateDecodeError::InvalidValue { value: 9, .. })
        ));
        assert_eq!(
            decode_state::<Vec<u8>>(&u64::MAX.to_le_bytes()),
            Err(StateDecodeError::Truncated)
        );
    }
}
