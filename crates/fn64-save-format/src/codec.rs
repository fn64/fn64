//! Deterministic little-endian wire codec and schema emitter for `fn64-save-format`.
//!
//! Design invariants (Spec R4 §5.2):
//! - Fixed-width little-endian integers only; `usize` never reaches the wire.
//! - One-byte enum tags and explicit `0`/`1` presence bytes.
//! - Floating-point values are encoded as exact IEEE-754 `u32` bit patterns.
//! - Every variable-length count is a `u32` checked against both an explicit
//!   upper bound and the remaining input length before allocation.
//! - Every struct and enum macro generates `encode`, `decode`, and schema text
//!   from the same field list, destructuring exhaustively without `..`.

use std::borrow::Cow;
use std::fmt::Write as _;

/// Wire-level decoding error for versioned machine payloads.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WireDecodeError {
    #[error("payload truncated while reading {what}")]
    Truncated { what: &'static str },
    #[error("payload has {0} unexpected trailing byte(s)")]
    TrailingBytes(usize),
    #[error("invalid machine payload magic")]
    InvalidMagic,
    #[error("unsupported machine format {found} (current reader supports up to {current})")]
    UnsupportedFormat { found: u32, current: u32 },
    #[error("invalid boolean byte {value:#x} for {what}")]
    InvalidBool { what: &'static str, value: u8 },
    #[error("invalid enum tag {tag:#x} for {what}")]
    InvalidTag { what: &'static str, tag: u8 },
    #[error("{what} length {len} exceeds limit {limit}")]
    LengthExceedsLimit {
        what: &'static str,
        len: u64,
        limit: u64,
    },
    #[error("invalid UTF-8/ASCII in {what}")]
    InvalidAscii { what: &'static str },
    #[error("invalid value {value:#x} for {what}")]
    InvalidValue { what: &'static str, value: u64 },
}

#[derive(Clone, Debug)]
enum WriterSink {
    Buf(Vec<u8>),
    Count(usize),
}

impl Default for WriterSink {
    fn default() -> Self {
        Self::Buf(Vec::new())
    }
}

/// Deterministic little-endian byte writer (supports zero-allocation byte counting).
#[derive(Clone, Debug, Default)]
pub struct WireWriter {
    sink: WriterSink,
}

impl WireWriter {
    pub fn new() -> Self {
        Self {
            sink: WriterSink::Buf(Vec::new()),
        }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            sink: WriterSink::Buf(Vec::with_capacity(capacity)),
        }
    }

    /// Create a zero-allocation counter writer to compute exact encoded length.
    pub fn counting() -> Self {
        Self {
            sink: WriterSink::Count(0),
        }
    }

    pub fn written_len(&self) -> usize {
        match &self.sink {
            WriterSink::Buf(buf) => buf.len(),
            WriterSink::Count(n) => *n,
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        match self.sink {
            WriterSink::Buf(buf) => buf,
            WriterSink::Count(_) => Vec::new(),
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        match &self.sink {
            WriterSink::Buf(buf) => buf.as_slice(),
            WriterSink::Count(_) => &[],
        }
    }

    pub fn write_u8(&mut self, value: u8) {
        match &mut self.sink {
            WriterSink::Buf(buf) => buf.push(value),
            WriterSink::Count(n) => *n = n.saturating_add(1),
        }
    }

    pub fn write_bool(&mut self, value: bool) {
        self.write_u8(u8::from(value));
    }

    pub fn write_u16(&mut self, value: u16) {
        self.write_raw(&value.to_le_bytes());
    }

    pub fn write_u32(&mut self, value: u32) {
        self.write_raw(&value.to_le_bytes());
    }

    pub fn write_u64(&mut self, value: u64) {
        self.write_raw(&value.to_le_bytes());
    }

    pub fn write_i8(&mut self, value: i8) {
        self.write_raw(&value.to_le_bytes());
    }

    pub fn write_i16(&mut self, value: i16) {
        self.write_raw(&value.to_le_bytes());
    }

    pub fn write_i32(&mut self, value: i32) {
        self.write_raw(&value.to_le_bytes());
    }

    pub fn write_i64(&mut self, value: i64) {
        self.write_raw(&value.to_le_bytes());
    }

    pub fn write_raw(&mut self, bytes: &[u8]) {
        match &mut self.sink {
            WriterSink::Buf(buf) => buf.extend_from_slice(bytes),
            WriterSink::Count(n) => *n = n.saturating_add(bytes.len()),
        }
    }

    pub fn write_len_u32(&mut self, len: usize) -> Result<(), WireDecodeError> {
        let len = u32::try_from(len).map_err(|_| WireDecodeError::LengthExceedsLimit {
            what: "wire length",
            len: len as u64,
            limit: u32::MAX.into(),
        })?;
        self.write_u32(len);
        Ok(())
    }
}

/// Bounded little-endian byte reader.
#[derive(Clone, Debug)]
pub struct WireReader<'a> {
    bytes: &'a [u8],
}

impl<'a> WireReader<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    pub const fn remaining(&self) -> usize {
        self.bytes.len()
    }

    pub fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], WireDecodeError> {
        let (head, tail) = self
            .bytes
            .split_at_checked(len)
            .ok_or(WireDecodeError::Truncated { what })?;
        self.bytes = tail;
        Ok(head)
    }

    pub fn take_array<const N: usize>(
        &mut self,
        what: &'static str,
    ) -> Result<[u8; N], WireDecodeError> {
        self.take(N, what)?
            .try_into()
            .map_err(|_| WireDecodeError::Truncated { what })
    }

    pub fn read_u8(&mut self, what: &'static str) -> Result<u8, WireDecodeError> {
        Ok(self.take_array::<1>(what)?[0])
    }

    pub fn read_bool(&mut self, what: &'static str) -> Result<bool, WireDecodeError> {
        match self.read_u8(what)? {
            0 => Ok(false),
            1 => Ok(true),
            value => Err(WireDecodeError::InvalidBool { what, value }),
        }
    }

    pub fn read_u16(&mut self, what: &'static str) -> Result<u16, WireDecodeError> {
        Ok(u16::from_le_bytes(self.take_array::<2>(what)?))
    }

    pub fn read_u32(&mut self, what: &'static str) -> Result<u32, WireDecodeError> {
        Ok(u32::from_le_bytes(self.take_array::<4>(what)?))
    }

    pub fn read_u64(&mut self, what: &'static str) -> Result<u64, WireDecodeError> {
        Ok(u64::from_le_bytes(self.take_array::<8>(what)?))
    }

    pub fn read_i8(&mut self, what: &'static str) -> Result<i8, WireDecodeError> {
        Ok(i8::from_le_bytes(self.take_array::<1>(what)?))
    }

    pub fn read_i16(&mut self, what: &'static str) -> Result<i16, WireDecodeError> {
        Ok(i16::from_le_bytes(self.take_array::<2>(what)?))
    }

    pub fn read_i32(&mut self, what: &'static str) -> Result<i32, WireDecodeError> {
        Ok(i32::from_le_bytes(self.take_array::<4>(what)?))
    }

    pub fn read_i64(&mut self, what: &'static str) -> Result<i64, WireDecodeError> {
        Ok(i64::from_le_bytes(self.take_array::<8>(what)?))
    }

    /// Read a `u32` element count bounded by `max_count` and by `min_elem_bytes`
    /// against remaining payload bytes so malicious counts cannot trigger OOM.
    pub fn read_bounded_count(
        &mut self,
        what: &'static str,
        max_count: u32,
        min_elem_bytes: usize,
    ) -> Result<usize, WireDecodeError> {
        let count = self.read_u32(what)?;
        if count > max_count {
            return Err(WireDecodeError::LengthExceedsLimit {
                what,
                len: u64::from(count),
                limit: u64::from(max_count),
            });
        }
        let count_usize = count as usize;
        let min_total = count_usize
            .checked_mul(min_elem_bytes)
            .ok_or(WireDecodeError::Truncated { what })?;
        if min_total > self.bytes.len() {
            return Err(WireDecodeError::Truncated { what });
        }
        Ok(count_usize)
    }

    pub fn finish(self) -> Result<(), WireDecodeError> {
        match self.bytes.len() {
            0 => Ok(()),
            extra => Err(WireDecodeError::TrailingBytes(extra)),
        }
    }
}

/// Deterministic canonical schema text builder.
#[derive(Clone, Debug, Default)]
pub struct SchemaWriter {
    out: String,
    indent: usize,
}

impl SchemaWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_string(self) -> String {
        self.out
    }

    pub fn line(&mut self, text: &str) {
        for _ in 0..self.indent {
            self.out.push_str("  ");
        }
        self.out.push_str(text);
        self.out.push('\n');
    }

    pub fn indented(&mut self, f: impl FnOnce(&mut Self)) {
        self.indent += 1;
        f(self);
        self.indent -= 1;
    }

    pub fn field_header(&mut self, name: &str, type_desc: &str, meta: &str) {
        let mut buf = String::new();
        if meta.is_empty() {
            let _ = write!(&mut buf, "{name}: {type_desc}");
        } else {
            let _ = write!(&mut buf, "{name}: {type_desc} [{meta}]");
        }
        self.line(&buf);
    }
}

/// Trait implemented by every versioned wire type.
pub trait WireCodec: Sized {
    /// Short single-line wire type descriptor (including endianness/size/bounds).
    fn wire_type_desc() -> String;

    fn encode(&self, out: &mut WireWriter);

    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError>;

    /// Emit nested schema structure (for structs/enums/collections).
    fn write_schema_body(_out: &mut SchemaWriter) {}
}

macro_rules! impl_int_wire_codec {
    ($($ty:ty => ($desc:literal, $write:ident, $read:ident)),* $(,)?) => {
        $(
            impl WireCodec for $ty {
                fn wire_type_desc() -> String {
                    $desc.to_owned()
                }
                fn encode(&self, out: &mut WireWriter) {
                    out.$write(*self);
                }
                fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
                    input.$read($desc)
                }
            }
        )*
    };
}

impl_int_wire_codec!(
    u8 => ("u8", write_u8, read_u8),
    u16 => ("u16le", write_u16, read_u16),
    u32 => ("u32le", write_u32, read_u32),
    u64 => ("u64le", write_u64, read_u64),
    i8 => ("i8", write_i8, read_i8),
    i16 => ("i16le", write_i16, read_i16),
    i32 => ("i32le", write_i32, read_i32),
    i64 => ("i64le", write_i64, read_i64),
);

impl WireCodec for bool {
    fn wire_type_desc() -> String {
        "bool(u8: 0|1)".to_owned()
    }
    fn encode(&self, out: &mut WireWriter) {
        out.write_bool(*self);
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        input.read_bool("bool")
    }
}

impl<T: WireCodec> WireCodec for Option<T> {
    fn wire_type_desc() -> String {
        format!("option<tag=u8(0|1), {}>", T::wire_type_desc())
    }
    fn encode(&self, out: &mut WireWriter) {
        match self {
            None => out.write_u8(0),
            Some(value) => {
                out.write_u8(1);
                value.encode(out);
            }
        }
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        match input.read_bool("option tag")? {
            false => Ok(None),
            true => Ok(Some(T::decode(input)?)),
        }
    }
    fn write_schema_body(out: &mut SchemaWriter) {
        T::write_schema_body(out);
    }
}

impl<T: WireCodec> WireCodec for Box<T> {
    fn wire_type_desc() -> String {
        T::wire_type_desc()
    }
    fn encode(&self, out: &mut WireWriter) {
        (**self).encode(out);
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        T::decode(input).map(Box::new)
    }
    fn write_schema_body(out: &mut SchemaWriter) {
        T::write_schema_body(out);
    }
}

impl<T: WireCodec, const N: usize> WireCodec for [T; N] {
    fn wire_type_desc() -> String {
        format!("array[{N}; {}]", T::wire_type_desc())
    }
    fn encode(&self, out: &mut WireWriter) {
        for item in self {
            item.encode(out);
        }
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        let mut items = Vec::with_capacity(N);
        for _ in 0..N {
            items.push(T::decode(input)?);
        }
        items
            .try_into()
            .map_err(|_| WireDecodeError::Truncated { what: "array" })
    }
    fn write_schema_body(out: &mut SchemaWriter) {
        T::write_schema_body(out);
    }
}

impl<A: WireCodec, B: WireCodec> WireCodec for (A, B) {
    fn wire_type_desc() -> String {
        format!("tuple({}, {})", A::wire_type_desc(), B::wire_type_desc())
    }
    fn encode(&self, out: &mut WireWriter) {
        self.0.encode(out);
        self.1.encode(out);
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        Ok((A::decode(input)?, B::decode(input)?))
    }
}

impl<A: WireCodec, B: WireCodec, C: WireCodec> WireCodec for (A, B, C) {
    fn wire_type_desc() -> String {
        format!(
            "tuple({}, {}, {})",
            A::wire_type_desc(),
            B::wire_type_desc(),
            C::wire_type_desc()
        )
    }
    fn encode(&self, out: &mut WireWriter) {
        self.0.encode(out);
        self.1.encode(out);
        self.2.encode(out);
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        Ok((A::decode(input)?, B::decode(input)?, C::decode(input)?))
    }
}

/// Fixed-length raw byte blob stored on the heap (e.g., 8 MiB RDRAM, 4 KiB DMEM/IMEM/TMEM).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixedBytes<const N: usize>(Box<[u8]>);

impl<const N: usize> FixedBytes<N> {
    pub fn zeroed() -> Self {
        Self(vec![0u8; N].into_boxed_slice())
    }

    pub fn try_from_vec(bytes: Vec<u8>) -> Result<Self, WireDecodeError> {
        if bytes.len() != N {
            return Err(WireDecodeError::LengthExceedsLimit {
                what: "fixed bytes",
                len: bytes.len() as u64,
                limit: N as u64,
            });
        }
        Ok(Self(bytes.into_boxed_slice()))
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

impl<const N: usize> WireCodec for FixedBytes<N> {
    fn wire_type_desc() -> String {
        format!("fixed_bytes[{N}]")
    }
    fn encode(&self, out: &mut WireWriter) {
        out.write_raw(&self.0);
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        let bytes = input.take(N, "fixed bytes")?;
        Ok(Self(bytes.to_vec().into_boxed_slice()))
    }
}

/// Fixed-length heap-allocated boolean array encoded as `N` explicit `0|1` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixedBools<const N: usize>(Box<[bool]>);

impl<const N: usize> FixedBools<N> {
    pub fn zeroed() -> Self {
        Self(vec![false; N].into_boxed_slice())
    }

    pub fn try_from_vec(values: Vec<bool>) -> Result<Self, WireDecodeError> {
        if values.len() != N {
            return Err(WireDecodeError::LengthExceedsLimit {
                what: "fixed bools",
                len: values.len() as u64,
                limit: N as u64,
            });
        }
        Ok(Self(values.into_boxed_slice()))
    }

    pub fn as_slice(&self) -> &[bool] {
        &self.0
    }

    pub fn as_mut_slice(&mut self) -> &mut [bool] {
        &mut self.0
    }
}

impl<const N: usize> WireCodec for FixedBools<N> {
    fn wire_type_desc() -> String {
        format!("fixed_bools[{N}; u8(0|1)]")
    }
    fn encode(&self, out: &mut WireWriter) {
        for &b in &self.0 {
            out.write_bool(b);
        }
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        let bytes = input.take(N, "fixed bools")?;
        let mut out = Vec::with_capacity(N);
        for &byte in bytes {
            match byte {
                0 => out.push(false),
                1 => out.push(true),
                value => {
                    return Err(WireDecodeError::InvalidBool {
                        what: "fixed bools",
                        value,
                    });
                }
            }
        }
        Ok(Self(out.into_boxed_slice()))
    }
}

fn check_length(what: &'static str, len: u64, limit: u32) -> Result<(), WireDecodeError> {
    if len > u64::from(limit) {
        return Err(WireDecodeError::LengthExceedsLimit { what, len, limit: limit.into() });
    }
    Ok(())
}

/// Bounded length-prefixed byte vector (`u32le` length <= `MAX`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundedBytes<const MAX: u32>(Vec<u8>);

impl<const MAX: u32> BoundedBytes<MAX> {
    pub fn try_from_vec(values: Vec<u8>) -> Result<Self, WireDecodeError> {
        check_length("bounded bytes", values.len() as u64, MAX)?;
        Ok(Self(values))
    }

    pub fn try_push(&mut self, value: u8) -> Result<(), WireDecodeError> {
        check_length("bounded bytes", self.0.len() as u64 + 1, MAX)?;
        self.0.push(value);
        Ok(())
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.0
    }
}


impl<const MAX: u32> WireCodec for BoundedBytes<MAX> {
    fn wire_type_desc() -> String {
        format!("bytes[len=u32le, max={MAX}]")
    }
    fn encode(&self, out: &mut WireWriter) {
        out.write_u32(self.0.len() as u32);
        out.write_raw(&self.0);
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        let len = input.read_bounded_count("bounded bytes", MAX, 1)?;
        let bytes = input.take(len, "bounded bytes")?;
        Ok(Self(bytes.to_vec()))
    }
}

/// Bounded printable-ASCII identifier string (`u32le` length <= `MAX`, bytes in `0x21..=0x7E`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedAscii<const MAX: u32>(Cow<'static, str>);

impl<const MAX: u32> BoundedAscii<MAX> {
    const fn validate(value: &str) -> Result<(), WireDecodeError> {
        let bytes = value.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX as usize {
            return Err(WireDecodeError::LengthExceedsLimit {
                what: "ascii identifier",
                len: bytes.len() as u64,
                limit: MAX as u64,
            });
        }
        let mut index = 0;
        while index < bytes.len() {
            if !bytes[index].is_ascii_graphic() {
                return Err(WireDecodeError::InvalidAscii { what: "ascii identifier" });
            }
            index += 1;
        }
        Ok(())
    }

    pub fn try_new(value: impl Into<String>) -> Result<Self, WireDecodeError> {
        let value = value.into();
        Self::validate(&value)?;
        Ok(Self(Cow::Owned(value)))
    }

    /// For compile-time validation of the built-in timing names.
    pub(crate) const fn literal(value: &'static str) -> Self {
        assert!(Self::validate(value).is_ok());
        Self(Cow::Borrowed(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn try_push(&mut self, value: char) -> Result<(), WireDecodeError> {
        if !value.is_ascii_graphic() {
            return Err(WireDecodeError::InvalidAscii { what: "ascii identifier" });
        }
        check_length("ascii identifier", self.0.len() as u64 + 1, MAX)?;
        self.0.to_mut().push(value);
        Ok(())
    }
}

impl<const MAX: u32> WireCodec for BoundedAscii<MAX> {
    fn wire_type_desc() -> String {
        format!("ascii[len=u32le, 1..={MAX}, 0x21..=0x7e]")
    }
    fn encode(&self, out: &mut WireWriter) {
        out.write_u32(self.0.len() as u32);
        out.write_raw(self.0.as_bytes());
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        let len = input.read_bounded_count("ascii identifier", MAX, 1)?;
        let raw = input.take(len, "ascii identifier")?;
        let text = std::str::from_utf8(raw)
            .map_err(|_| WireDecodeError::InvalidAscii { what: "ascii identifier" })?;
        Self::try_new(text)
    }
}

/// Bounded length-prefixed list (`u32le` count <= `MAX`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedVec<T, const MAX: u32, const MIN_ELEM_BYTES: usize = 1>(Vec<T>);

impl<T, const MAX: u32, const MIN_ELEM_BYTES: usize> BoundedVec<T, MAX, MIN_ELEM_BYTES> {
    pub fn try_from_vec(values: Vec<T>) -> Result<Self, WireDecodeError> {
        check_length("bounded list", values.len() as u64, MAX)?;
        Ok(Self(values))
    }

    pub(crate) fn singleton(value: T) -> Self {
        const { assert!(MAX > 0) };
        Self(vec![value])
    }

    pub fn try_push(&mut self, value: T) -> Result<(), WireDecodeError> {
        check_length("bounded list", self.0.len() as u64 + 1, MAX)?;
        self.0.push(value);
        Ok(())
    }

    pub fn as_slice(&self) -> &[T] {
        &self.0
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.0
    }
}


impl<T, const MAX: u32, const MIN_ELEM_BYTES: usize> Default
    for BoundedVec<T, MAX, MIN_ELEM_BYTES>
{
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: WireCodec, const MAX: u32, const MIN_ELEM_BYTES: usize> WireCodec
    for BoundedVec<T, MAX, MIN_ELEM_BYTES>
{
    fn wire_type_desc() -> String {
        format!("list[len=u32le, max={MAX}; {}]", T::wire_type_desc())
    }
    fn encode(&self, out: &mut WireWriter) {
        out.write_u32(self.0.len() as u32);
        for item in &self.0 {
            item.encode(out);
        }
    }
    fn decode(input: &mut WireReader<'_>) -> Result<Self, WireDecodeError> {
        let count = input.read_bounded_count("bounded list", MAX, MIN_ELEM_BYTES)?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            items.push(T::decode(input)?);
        }
        Ok(Self(items))
    }
    fn write_schema_body(out: &mut SchemaWriter) {
        T::write_schema_body(out);
    }
}

/// Macro generating `WireCodec` for a struct with exhaustive field destructuring
/// and automatic schema emission (including optional range/unit annotations).
#[macro_export]
macro_rules! wire_struct {
    (
        $ty:ty {
            $( $field:ident : $fty:ty $( [ $meta:literal ] )? ),* $(,)?
        }
    ) => {
        impl $crate::codec::WireCodec for $ty {
            fn wire_type_desc() -> String {
                concat!("struct ", stringify!($ty)).to_owned()
            }

            fn encode(&self, out: &mut $crate::codec::WireWriter) {
                let Self { $($field),* } = self;
                $(
                    <$fty as $crate::codec::WireCodec>::encode($field, out);
                )*
            }

            fn decode(
                input: &mut $crate::codec::WireReader<'_>,
            ) -> Result<Self, $crate::codec::WireDecodeError> {
                Ok(Self {
                    $(
                        $field: <$fty as $crate::codec::WireCodec>::decode(input)?,
                    )*
                })
            }

            fn write_schema_body(out: &mut $crate::codec::SchemaWriter) {
                out.indented(|out| {
                    $(
                        let meta = concat!($($meta)?);
                        out.field_header(
                            stringify!($field),
                            &<$fty as $crate::codec::WireCodec>::wire_type_desc(),
                            meta,
                        );
                        <$fty as $crate::codec::WireCodec>::write_schema_body(out);
                    )*
                });
            }
        }
    };
}

/// Macro generating `WireCodec` for an enum with explicit 1-byte wire tags
/// and exhaustive variant matching + schema emission.
#[macro_export]
macro_rules! wire_enum {
    (
        $ty:ty {
            $(
                $tag:literal => $variant:ident $( { $( $field:ident : $fty:ty $( [ $meta:literal ] )? ),* $(,)? } )?
            ),* $(,)?
        }
    ) => {
        impl $crate::codec::WireCodec for $ty {
            fn wire_type_desc() -> String {
                concat!("enum ", stringify!($ty), "(tag=u8)").to_owned()
            }

            fn encode(&self, out: &mut $crate::codec::WireWriter) {
                match self {
                    $(
                        Self::$variant $( { $($field),* } )? => {
                            out.write_u8($tag);
                            $(
                                $(
                                    <$fty as $crate::codec::WireCodec>::encode($field, out);
                                )*
                            )?
                        }
                    )*
                }
            }

            fn decode(
                input: &mut $crate::codec::WireReader<'_>,
            ) -> Result<Self, $crate::codec::WireDecodeError> {
                match input.read_u8(stringify!($ty))? {
                    $(
                        $tag => Ok(Self::$variant $( {
                            $(
                                $field: <$fty as $crate::codec::WireCodec>::decode(input)?,
                            )*
                        } )?),
                    )*
                    tag => Err($crate::codec::WireDecodeError::InvalidTag {
                        what: stringify!($ty),
                        tag,
                    }),
                }
            }

            fn write_schema_body(out: &mut $crate::codec::SchemaWriter) {
                out.indented(|out| {
                    $(
                        out.line(concat!("tag ", stringify!($tag), " => ", stringify!($variant)));
                        $(
                            out.indented(|out| {
                                $(
                                    let meta = concat!($($meta)?);
                                    out.field_header(
                                        stringify!($field),
                                        &<$fty as $crate::codec::WireCodec>::wire_type_desc(),
                                        meta,
                                    );
                                    <$fty as $crate::codec::WireCodec>::write_schema_body(out);
                                )*
                            });
                        )?
                    )*
                });
            }
        }
    };
}
