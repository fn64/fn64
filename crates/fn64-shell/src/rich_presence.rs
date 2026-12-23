//! Presentation-only read-only RDRAM memory watchers for Discord Rich Presence
//! and achievements hooks.
//!
//! ## Safety & Determinism Invariant
//!
//! Watchers receive strictly immutable [`fn64_runtime::RdramView`] borrows
//! (`&[u8]`). They never mutate guest RDRAM, never touch `fn64-abi` device or
//! scheduler state, and never block the emulation thread on network or IPC I/O.
//! Downstream sinks receive deduplicated, edge-triggered [`WatcherEvent`]s over
//! non-blocking boundaries so enabling or disabling watchers cannot perturb
//! guest simulation digests or timing.
//!
//! Note on cadence: `Shell::pump` polls [`RdramWatcherDriver`] once per pump
//! after `emu_pump` when `vi_swap_count()` advances, matching
//! `TransformInterpolationHook`. Multi-swap pumps are therefore coalesced into
//! one watcher poll.

use fn64_runtime::{RdramAddr, RdramView};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

/// Maximum logical byte length for [`WatchValueType::Bytes`].
pub const MAX_WATCH_BYTES: usize = 64;
/// Maximum logical byte length for [`WatchValueType::AsciiZ`].
pub const MAX_WATCH_ASCII_LEN: usize = 128;
/// Maximum pointer-chasing hops for [`WatchAddress::PointerChain`].
pub const MAX_POINTER_CHAIN_DEPTH: usize = 8;

/// Error returned when validating or reading a read-only RDRAM watch.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WatchError {
    #[error("RDRAM watch specification id must not be empty")]
    EmptyWatchId,
    #[error("conflicting duplicate RDRAM watch id `{0}`")]
    DuplicateWatchId(String),
    #[error(
        "watch `{id}` address {addr:#010x} is not a mapped KSEG0/KSEG1/physical RDRAM address"
    )]
    InvalidRdramAddress { id: String, addr: u32 },
    #[error("watch `{id}` address {addr:#010x} is not {align}-byte aligned")]
    UnalignedAddress { id: String, addr: u32, align: u32 },
    #[error(
        "watch `{id}` range {offset:#x}..{end:#x} exceeds RDRAM size {rdram_len:#x}",
        end = offset.saturating_add(*len)
    )]
    OutOfBounds {
        id: String,
        offset: usize,
        len: usize,
        rdram_len: usize,
    },
    #[error("watch `{id}` encountered null pointer at chain hop {step}")]
    NullPointer { id: String, step: usize },
    #[error("watch `{id}` pointer chain depth {depth} must be in 1..={MAX_POINTER_CHAIN_DEPTH}")]
    InvalidPointerChainDepth { id: String, depth: usize },
    #[error("watch `{id}` bit index {bit} is out of range for {max_bits}-bit width")]
    InvalidBitIndex { id: String, bit: u8, max_bits: u8 },
    #[error("watch `{id}` length {len} must be in 1..={max}")]
    InvalidLength { id: String, len: usize, max: usize },
    #[error("achievement rule `{rule_id}` references undeclared watch id `{watch_id}`")]
    UnknownWatchId { rule_id: String, watch_id: String },
    #[error("achievement rule id must not be empty")]
    EmptyRuleId,
    #[error("duplicate achievement rule id `{0}`")]
    DuplicateRuleId(String),
    #[error("achievement rule `{rule_id}` contains an empty `{group}` condition group")]
    EmptyConditionGroup {
        rule_id: String,
        group: &'static str,
    },
    #[error(
        "achievement rule `{rule_id}` condition on watch `{watch_id}` expects {expected}, but watch is {actual}"
    )]
    ConditionTypeMismatch {
        rule_id: String,
        watch_id: String,
        expected: &'static str,
        actual: &'static str,
    },
    #[error(
        "achievement rule `{rule_id}` byte-slice comparison on watch `{watch_id}` has length {actual_len}, expected {expected_len}"
    )]
    ConditionBytesLengthMismatch {
        rule_id: String,
        watch_id: String,
        expected_len: usize,
        actual_len: usize,
    },
}

/// Logical N64 RDRAM address expression for a read-only watcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatchAddress {
    /// Direct N64 physical (`0x00xx_xxxx`), KSEG0 (`0x80xx_xxxx`), or KSEG1 (`0xA0xx_xxxx`) address.
    Direct(u32),
    /// Base pointer address followed by 1..=[`MAX_POINTER_CHAIN_DEPTH`] signed byte offsets.
    ///
    /// For `offsets = [o0, o1]`, reads `p0 = *(u32*)base`, then `p1 = *(u32*)(p0 + o0)`,
    /// and reads the watched value at `p1 + o1`.
    PointerChain { base: u32, offsets: Vec<i32> },
}

/// Typed interpretation of the watched RDRAM location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatchValueType {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    F32,
    /// Single bit (`0..8`) of the byte at the watched address.
    BitFlag {
        bit: u8,
    },
    /// Fixed logical byte sequence (`1..=MAX_WATCH_BYTES`).
    Bytes {
        len: usize,
    },
    /// NUL-terminated logical byte string (`1..=MAX_WATCH_ASCII_LEN`).
    AsciiZ {
        max_len: usize,
    },
}

impl WatchValueType {
    pub const fn byte_len(self) -> usize {
        match self {
            Self::U8 | Self::I8 | Self::BitFlag { .. } => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::Bytes { len } => len,
            Self::AsciiZ { max_len } => max_len,
        }
    }

    pub const fn required_align(self) -> u32 {
        match self {
            Self::U8
            | Self::I8
            | Self::BitFlag { .. }
            | Self::Bytes { .. }
            | Self::AsciiZ { .. } => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
        }
    }

    pub const fn type_name(self) -> &'static str {
        match self {
            Self::U8 => "U8",
            Self::I8 => "I8",
            Self::U16 => "U16",
            Self::I16 => "I16",
            Self::U32 => "U32",
            Self::I32 => "I32",
            Self::F32 => "F32",
            Self::BitFlag { .. } => "BitFlag",
            Self::Bytes { .. } => "Bytes",
            Self::AsciiZ { .. } => "AsciiZ",
        }
    }

    pub const fn unsigned_bit_width(self) -> Option<u8> {
        match self {
            Self::U8 => Some(8),
            Self::U16 => Some(16),
            Self::U32 => Some(32),
            _ => None,
        }
    }

    pub const fn is_integer(self) -> bool {
        matches!(
            self,
            Self::U8 | Self::I8 | Self::U16 | Self::I16 | Self::U32 | Self::I32
        )
    }

    fn validate_value(
        self,
        rule_id: &str,
        watch_id: &str,
        value: &WatchValue,
    ) -> Result<(), WatchError> {
        let matches_kind = match (self, value) {
            (Self::U8, WatchValue::U8(_))
            | (Self::I8, WatchValue::I8(_))
            | (Self::U16, WatchValue::U16(_))
            | (Self::I16, WatchValue::I16(_))
            | (Self::U32, WatchValue::U32(_))
            | (Self::I32, WatchValue::I32(_))
            | (Self::F32, WatchValue::F32(_))
            | (Self::BitFlag { .. }, WatchValue::Bool(_))
            | (Self::AsciiZ { .. }, WatchValue::Text(_)) => true,
            (Self::Bytes { len }, WatchValue::Bytes(bytes)) => {
                if bytes.len() != len {
                    return Err(WatchError::ConditionBytesLengthMismatch {
                        rule_id: rule_id.to_owned(),
                        watch_id: watch_id.to_owned(),
                        expected_len: len,
                        actual_len: bytes.len(),
                    });
                }
                true
            }
            _ => false,
        };
        if matches_kind {
            Ok(())
        } else {
            Err(WatchError::ConditionTypeMismatch {
                rule_id: rule_id.to_owned(),
                watch_id: watch_id.to_owned(),
                expected: value.type_name(),
                actual: self.type_name(),
            })
        }
    }
}

/// Declarative specification of one read-only RDRAM watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RdramWatchSpec {
    pub id: String,
    pub address: WatchAddress,
    pub value_type: WatchValueType,
}

impl RdramWatchSpec {
    pub fn direct(id: impl Into<String>, addr: u32, value_type: WatchValueType) -> Self {
        Self {
            id: id.into(),
            address: WatchAddress::Direct(addr),
            value_type,
        }
    }

    pub fn pointer_chain(
        id: impl Into<String>,
        base: u32,
        offsets: Vec<i32>,
        value_type: WatchValueType,
    ) -> Self {
        Self {
            id: id.into(),
            address: WatchAddress::PointerChain { base, offsets },
            value_type,
        }
    }

    pub fn validate(&self) -> Result<(), WatchError> {
        if self.id.trim().is_empty() {
            return Err(WatchError::EmptyWatchId);
        }
        match self.value_type {
            WatchValueType::BitFlag { bit } if bit >= 8 => {
                return Err(WatchError::InvalidBitIndex {
                    id: self.id.clone(),
                    bit,
                    max_bits: 8,
                });
            }
            WatchValueType::Bytes { len } if len == 0 || len > MAX_WATCH_BYTES => {
                return Err(WatchError::InvalidLength {
                    id: self.id.clone(),
                    len,
                    max: MAX_WATCH_BYTES,
                });
            }
            WatchValueType::AsciiZ { max_len } if max_len == 0 || max_len > MAX_WATCH_ASCII_LEN => {
                return Err(WatchError::InvalidLength {
                    id: self.id.clone(),
                    len: max_len,
                    max: MAX_WATCH_ASCII_LEN,
                });
            }
            _ => {}
        }
        match &self.address {
            WatchAddress::Direct(addr) => {
                let phys =
                    physical_offset(*addr).ok_or_else(|| WatchError::InvalidRdramAddress {
                        id: self.id.clone(),
                        addr: *addr,
                    })?;
                let align = self.value_type.required_align();
                if align > 1 && !(phys as u32).is_multiple_of(align) {
                    return Err(WatchError::UnalignedAddress {
                        id: self.id.clone(),
                        addr: *addr,
                        align,
                    });
                }
            }
            WatchAddress::PointerChain { base, offsets } => {
                if offsets.is_empty() || offsets.len() > MAX_POINTER_CHAIN_DEPTH {
                    return Err(WatchError::InvalidPointerChainDepth {
                        id: self.id.clone(),
                        depth: offsets.len(),
                    });
                }
                let phys =
                    physical_offset(*base).ok_or_else(|| WatchError::InvalidRdramAddress {
                        id: self.id.clone(),
                        addr: *base,
                    })?;
                if !(phys as u32).is_multiple_of(4) {
                    return Err(WatchError::UnalignedAddress {
                        id: self.id.clone(),
                        addr: *base,
                        align: 4,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Decoded value returned by a read-only RDRAM watch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WatchValue {
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U32(u32),
    I32(i32),
    F32(f32),
    Bool(bool),
    Bytes(Vec<u8>),
    Text(String),
}

impl PartialEq for WatchValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::U8(a), Self::U8(b)) => a == b,
            (Self::I8(a), Self::I8(b)) => a == b,
            (Self::U16(a), Self::U16(b)) => a == b,
            (Self::I16(a), Self::I16(b)) => a == b,
            (Self::U32(a), Self::U32(b)) => a == b,
            (Self::I32(a), Self::I32(b)) => a == b,
            (Self::F32(a), Self::F32(b)) => a.to_bits() == b.to_bits(),
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (Self::Text(a), Self::Text(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for WatchValue {}

impl WatchValue {
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::U8(_) => "U8",
            Self::I8(_) => "I8",
            Self::U16(_) => "U16",
            Self::I16(_) => "I16",
            Self::U32(_) => "U32",
            Self::I32(_) => "I32",
            Self::F32(_) => "F32",
            Self::Bool(_) => "BitFlag (Bool)",
            Self::Bytes(_) => "Bytes",
            Self::Text(_) => "AsciiZ (Text)",
        }
    }

    pub const fn as_u64(&self) -> Option<u64> {
        match *self {
            Self::U8(v) => Some(v as u64),
            Self::U16(v) => Some(v as u64),
            Self::U32(v) => Some(v as u64),
            _ => None,
        }
    }

    pub const fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::I8(v) => Some(v as i64),
            Self::I16(v) => Some(v as i64),
            Self::I32(v) => Some(v as i64),
            Self::U8(v) => Some(v as i64),
            Self::U16(v) => Some(v as i64),
            Self::U32(v) => Some(v as i64),
            _ => None,
        }
    }

    pub const fn as_f32(&self) -> Option<f32> {
        match *self {
            Self::F32(v) => Some(v),
            _ => None,
        }
    }

    pub const fn as_bool(&self) -> Option<bool> {
        match *self {
            Self::Bool(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

/// Convert a physical, KSEG0, or KSEG1 N64 RDRAM address to its physical byte offset.
pub const fn physical_offset(addr: u32) -> Option<usize> {
    match addr >> 24 {
        0x00 | 0x80 | 0xA0 => Some((addr & 0x00FF_FFFF) as usize),
        _ => None,
    }
}

fn checked_read_u32(rdram: RdramView<'_>, id: &str, addr: u32) -> Result<u32, WatchError> {
    let offset = physical_offset(addr).ok_or_else(|| WatchError::InvalidRdramAddress {
        id: id.to_owned(),
        addr,
    })?;
    if !(offset as u32).is_multiple_of(4) {
        return Err(WatchError::UnalignedAddress {
            id: id.to_owned(),
            addr,
            align: 4,
        });
    }
    if offset.checked_add(4).is_none_or(|end| end > rdram.len()) {
        return Err(WatchError::OutOfBounds {
            id: id.to_owned(),
            offset,
            len: 4,
            rdram_len: rdram.len(),
        });
    }
    Ok(rdram.read_u32(RdramAddr::from_offset(offset as u32)))
}

fn resolve_target_offset(
    rdram: RdramView<'_>,
    spec: &RdramWatchSpec,
) -> Result<(u32, usize), WatchError> {
    match &spec.address {
        WatchAddress::Direct(addr) => {
            let offset = physical_offset(*addr).ok_or_else(|| WatchError::InvalidRdramAddress {
                id: spec.id.clone(),
                addr: *addr,
            })?;
            Ok((*addr, offset))
        }
        WatchAddress::PointerChain { base, offsets } => {
            let mut ptr = checked_read_u32(rdram, &spec.id, *base)?;
            if ptr == 0 {
                return Err(WatchError::NullPointer {
                    id: spec.id.clone(),
                    step: 0,
                });
            }
            for (idx, &delta) in offsets.iter().enumerate() {
                let next_addr = (ptr as i64)
                    .checked_add(i64::from(delta))
                    .and_then(|v| u32::try_from(v).ok());
                let Some(next_addr) = next_addr else {
                    return Err(WatchError::InvalidRdramAddress {
                        id: spec.id.clone(),
                        addr: ptr.wrapping_add_signed(delta),
                    });
                };
                if idx + 1 == offsets.len() {
                    let offset = physical_offset(next_addr).ok_or_else(|| {
                        WatchError::InvalidRdramAddress {
                            id: spec.id.clone(),
                            addr: next_addr,
                        }
                    })?;
                    return Ok((next_addr, offset));
                }
                ptr = checked_read_u32(rdram, &spec.id, next_addr)?;
                if ptr == 0 {
                    return Err(WatchError::NullPointer {
                        id: spec.id.clone(),
                        step: idx + 1,
                    });
                }
            }
            Err(WatchError::InvalidPointerChainDepth {
                id: spec.id.clone(),
                depth: offsets.len(),
            })
        }
    }
}

/// Evaluate a single read-only RDRAM watch against an immutable [`RdramView`].
pub fn read_watch(rdram: RdramView<'_>, spec: &RdramWatchSpec) -> Result<WatchValue, WatchError> {
    spec.validate()?;
    let (resolved_addr, offset) = resolve_target_offset(rdram, spec)?;
    let align = spec.value_type.required_align();
    if align > 1 && !(offset as u32).is_multiple_of(align) {
        return Err(WatchError::UnalignedAddress {
            id: spec.id.clone(),
            addr: resolved_addr,
            align,
        });
    }
    if let WatchValueType::AsciiZ { max_len } = spec.value_type {
        if offset >= rdram.len() {
            return Err(WatchError::OutOfBounds {
                id: spec.id.clone(),
                offset,
                len: max_len,
                rdram_len: rdram.len(),
            });
        }
        let readable = max_len.min(rdram.len() - offset);
        let raw = rdram.read_logical_bytes(RdramAddr::from_offset(offset as u32), readable as u32);
        if let Some(nul_pos) = raw.iter().position(|&b| b == 0) {
            return Ok(WatchValue::Text(
                String::from_utf8_lossy(&raw[..nul_pos]).into_owned(),
            ));
        }
        if readable < max_len {
            return Err(WatchError::OutOfBounds {
                id: spec.id.clone(),
                offset,
                len: max_len,
                rdram_len: rdram.len(),
            });
        }
        return Ok(WatchValue::Text(String::from_utf8_lossy(&raw).into_owned()));
    }

    let len = spec.value_type.byte_len();
    if offset.checked_add(len).is_none_or(|end| end > rdram.len()) {
        return Err(WatchError::OutOfBounds {
            id: spec.id.clone(),
            offset,
            len,
            rdram_len: rdram.len(),
        });
    }
    let addr = RdramAddr::from_offset(offset as u32);
    Ok(match spec.value_type {
        WatchValueType::U8 => WatchValue::U8(rdram.read_u8(addr)),
        WatchValueType::I8 => WatchValue::I8(rdram.read_i8(addr)),
        WatchValueType::U16 => WatchValue::U16(rdram.read_u16(addr)),
        WatchValueType::I16 => WatchValue::I16(rdram.read_i16(addr)),
        WatchValueType::U32 => WatchValue::U32(rdram.read_u32(addr)),
        WatchValueType::I32 => WatchValue::I32(rdram.read_i32(addr)),
        WatchValueType::F32 => WatchValue::F32(f32::from_bits(rdram.read_u32(addr))),
        WatchValueType::BitFlag { bit } => {
            WatchValue::Bool(((rdram.read_u8(addr) >> bit) & 1) != 0)
        }
        WatchValueType::Bytes { len } => {
            WatchValue::Bytes(rdram.read_logical_bytes(addr, len as u32))
        }
        WatchValueType::AsciiZ { .. } => unreachable!("handled above"),
    })
}

/// Read-only snapshot handed to [`RichPresenceHook`] and [`AchievementHook`]
/// when `RdramWatcherDriver::poll` runs on advancing VI swap counts.
pub struct RdramWatchSnapshot<'a> {
    swap_count: u64,
    rdram: RdramView<'a>,
    current: &'a BTreeMap<String, Result<WatchValue, WatchError>>,
    previous: &'a BTreeMap<String, WatchValue>,
}

impl<'a> RdramWatchSnapshot<'a> {
    pub const fn swap_count(&self) -> u64 {
        self.swap_count
    }

    pub const fn rdram(&self) -> RdramView<'a> {
        self.rdram
    }

    pub fn get(&self, id: &str) -> Option<&'a WatchValue> {
        self.current.get(id).and_then(|res| res.as_ref().ok())
    }

    pub fn previous(&self, id: &str) -> Option<&'a WatchValue> {
        self.previous.get(id)
    }

    pub fn error(&self, id: &str) -> Option<&'a WatchError> {
        self.current.get(id).and_then(|res| res.as_ref().err())
    }

    pub fn get_u64(&self, id: &str) -> Option<u64> {
        self.get(id).and_then(WatchValue::as_u64)
    }

    pub fn get_i64(&self, id: &str) -> Option<i64> {
        self.get(id).and_then(WatchValue::as_i64)
    }

    pub fn get_f32(&self, id: &str) -> Option<f32> {
        self.get(id).and_then(WatchValue::as_f32)
    }

    pub fn get_bool(&self, id: &str) -> Option<bool> {
        self.get(id).and_then(WatchValue::as_bool)
    }

    pub fn get_str(&self, id: &str) -> Option<&'a str> {
        self.get(id).and_then(WatchValue::as_str)
    }
}

/// Discord Rich Presence activity state derived from read-only guest RDRAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RichPresenceState {
    pub details: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub large_image_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub large_image_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_image_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_image_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub party_size: Option<(u32, u32)>,
}

impl RichPresenceState {
    pub fn new(details: impl Into<String>) -> Self {
        Self {
            details: details.into(),
            state: None,
            large_image_key: None,
            large_image_text: None,
            small_image_key: None,
            small_image_text: None,
            party_size: None,
        }
    }

    pub fn with_state(mut self, state: impl Into<String>) -> Self {
        self.state = Some(state.into());
        self
    }

    /// Format a Discord IPC `SET_ACTIVITY` JSON payload (pure data; zero I/O).
    pub fn to_discord_activity_json(&self, pid: u32, nonce: &str) -> serde_json::Value {
        let mut activity = serde_json::Map::new();
        activity.insert(
            "details".to_owned(),
            serde_json::Value::String(self.details.clone()),
        );
        if let Some(state) = &self.state {
            activity.insert("state".to_owned(), serde_json::Value::String(state.clone()));
        }
        let mut assets = serde_json::Map::new();
        if let Some(key) = &self.large_image_key {
            assets.insert(
                "large_image".to_owned(),
                serde_json::Value::String(key.clone()),
            );
        }
        if let Some(text) = &self.large_image_text {
            assets.insert(
                "large_text".to_owned(),
                serde_json::Value::String(text.clone()),
            );
        }
        if let Some(key) = &self.small_image_key {
            assets.insert(
                "small_image".to_owned(),
                serde_json::Value::String(key.clone()),
            );
        }
        if let Some(text) = &self.small_image_text {
            assets.insert(
                "small_text".to_owned(),
                serde_json::Value::String(text.clone()),
            );
        }
        if !assets.is_empty() {
            activity.insert("assets".to_owned(), serde_json::Value::Object(assets));
        }
        if let Some((current, max)) = self.party_size {
            activity.insert(
                "party".to_owned(),
                serde_json::json!({ "size": [current, max] }),
            );
        }
        serde_json::json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": pid,
                "activity": serde_json::Value::Object(activity),
            },
            "nonce": nonce,
        })
    }
}

/// Optional per-title Presentation-only Discord Rich Presence hook.
///
/// Strictly read-only: receives [`RdramWatchSnapshot`] carrying only an
/// immutable [`RdramView`].
pub trait RichPresenceHook: Send + Sync {
    fn watches(&self) -> &[RdramWatchSpec];
    fn evaluate(&self, snapshot: &RdramWatchSnapshot<'_>) -> Option<RichPresenceState>;
}

/// Declarative predicate over read-only RDRAM watch values for achievements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AchievementCondition {
    Equals {
        watch_id: String,
        expected: WatchValue,
    },
    NotEquals {
        watch_id: String,
        unexpected: WatchValue,
    },
    UnsignedAtLeast {
        watch_id: String,
        min: u64,
    },
    UnsignedBelow {
        watch_id: String,
        max_exclusive: u64,
    },
    SignedAtLeast {
        watch_id: String,
        min: i64,
    },
    /// Edge-triggered transition: previous poll matched `from`, current poll matches `to`.
    ChangedFromTo {
        watch_id: String,
        from: WatchValue,
        to: WatchValue,
    },
    BitSet {
        watch_id: String,
        bit: u8,
    },
    AllOf(Vec<AchievementCondition>),
    AnyOf(Vec<AchievementCondition>),
}

impl AchievementCondition {
    /// Validate that every referenced watch exists and that its declared
    /// [`WatchValueType`] and bit width are compatible with this predicate.
    /// Rejects type mismatches, out-of-width bit indices, and empty combinator
    /// groups loudly instead of silently returning `false` or false-unlocking.
    pub fn validate(
        &self,
        rule_id: &str,
        watches: &BTreeMap<String, RdramWatchSpec>,
    ) -> Result<(), WatchError> {
        let lookup = |watch_id: &str| -> Result<&RdramWatchSpec, WatchError> {
            watches
                .get(watch_id)
                .ok_or_else(|| WatchError::UnknownWatchId {
                    rule_id: rule_id.to_owned(),
                    watch_id: watch_id.to_owned(),
                })
        };
        match self {
            Self::Equals { watch_id, expected } => {
                let spec = lookup(watch_id)?;
                spec.value_type.validate_value(rule_id, watch_id, expected)
            }
            Self::NotEquals {
                watch_id,
                unexpected,
            } => {
                let spec = lookup(watch_id)?;
                spec.value_type
                    .validate_value(rule_id, watch_id, unexpected)
            }
            Self::UnsignedAtLeast { watch_id, .. } | Self::UnsignedBelow { watch_id, .. } => {
                let spec = lookup(watch_id)?;
                if spec.value_type.unsigned_bit_width().is_none() {
                    return Err(WatchError::ConditionTypeMismatch {
                        rule_id: rule_id.to_owned(),
                        watch_id: watch_id.clone(),
                        expected: "unsigned integer (U8/U16/U32)",
                        actual: spec.value_type.type_name(),
                    });
                }
                Ok(())
            }
            Self::SignedAtLeast { watch_id, .. } => {
                let spec = lookup(watch_id)?;
                if !spec.value_type.is_integer() {
                    return Err(WatchError::ConditionTypeMismatch {
                        rule_id: rule_id.to_owned(),
                        watch_id: watch_id.clone(),
                        expected: "integer (I8/I16/I32/U8/U16/U32)",
                        actual: spec.value_type.type_name(),
                    });
                }
                Ok(())
            }
            Self::ChangedFromTo { watch_id, from, to } => {
                let spec = lookup(watch_id)?;
                spec.value_type.validate_value(rule_id, watch_id, from)?;
                spec.value_type.validate_value(rule_id, watch_id, to)
            }
            Self::BitSet { watch_id, bit } => {
                let spec = lookup(watch_id)?;
                let Some(max_bits) = spec.value_type.unsigned_bit_width() else {
                    return Err(WatchError::ConditionTypeMismatch {
                        rule_id: rule_id.to_owned(),
                        watch_id: watch_id.clone(),
                        expected: "unsigned integer (U8/U16/U32)",
                        actual: spec.value_type.type_name(),
                    });
                };
                if *bit >= max_bits {
                    return Err(WatchError::InvalidBitIndex {
                        id: watch_id.clone(),
                        bit: *bit,
                        max_bits,
                    });
                }
                Ok(())
            }
            Self::AllOf(children) => {
                if children.is_empty() {
                    return Err(WatchError::EmptyConditionGroup {
                        rule_id: rule_id.to_owned(),
                        group: "AllOf",
                    });
                }
                for child in children {
                    child.validate(rule_id, watches)?;
                }
                Ok(())
            }
            Self::AnyOf(children) => {
                if children.is_empty() {
                    return Err(WatchError::EmptyConditionGroup {
                        rule_id: rule_id.to_owned(),
                        group: "AnyOf",
                    });
                }
                for child in children {
                    child.validate(rule_id, watches)?;
                }
                Ok(())
            }
        }
    }

    pub fn evaluate(&self, snapshot: &RdramWatchSnapshot<'_>) -> bool {
        match self {
            Self::Equals { watch_id, expected } => snapshot.get(watch_id) == Some(expected),
            Self::NotEquals {
                watch_id,
                unexpected,
            } => snapshot.get(watch_id).is_some_and(|v| v != unexpected),
            Self::UnsignedAtLeast { watch_id, min } => {
                snapshot.get_u64(watch_id).is_some_and(|v| v >= *min)
            }
            Self::UnsignedBelow {
                watch_id,
                max_exclusive,
            } => snapshot
                .get_u64(watch_id)
                .is_some_and(|v| v < *max_exclusive),
            Self::SignedAtLeast { watch_id, min } => {
                snapshot.get_i64(watch_id).is_some_and(|v| v >= *min)
            }
            Self::ChangedFromTo { watch_id, from, to } => {
                snapshot.previous(watch_id) == Some(from) && snapshot.get(watch_id) == Some(to)
            }
            Self::BitSet { watch_id, bit } => {
                if *bit >= 32 {
                    return false;
                }
                snapshot
                    .get_u64(watch_id)
                    .is_some_and(|v| ((v >> u64::from(*bit)) & 1) != 0)
            }
            Self::AllOf(children) => {
                !children.is_empty() && children.iter().all(|c| c.evaluate(snapshot))
            }
            Self::AnyOf(children) => children.iter().any(|c| c.evaluate(snapshot)),
        }
    }
}

/// Declarative achievement rule evaluated against read-only RDRAM watches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AchievementRule {
    pub id: String,
    pub title: String,
    pub description: String,
    pub condition: AchievementCondition,
}

/// Edge-triggered achievement unlock emitted at most once per achievement id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AchievementUnlock {
    pub id: String,
    pub title: String,
    pub description: String,
    pub swap_count: u64,
}

/// Optional per-title Presentation-only achievements hook.
pub trait AchievementHook: Send + Sync {
    fn watches(&self) -> &[RdramWatchSpec];
    fn rules(&self) -> &[AchievementRule];
    fn custom_unlocks(&self, _snapshot: &RdramWatchSnapshot<'_>) -> Vec<AchievementUnlock> {
        Vec::new()
    }
}

/// Event emitted off the emulation hot path when Rich Presence changes or an
/// achievement unlocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatcherEvent {
    RichPresenceUpdated(Option<RichPresenceState>),
    AchievementUnlocked(AchievementUnlock),
}

/// Non-blocking sink for read-only RDRAM watcher events.
pub trait WatcherSink: Send {
    fn on_event(&mut self, event: WatcherEvent);
}

/// No-op sink used when no external Rich Presence / achievements transport is attached.
#[derive(Debug, Default)]
pub struct NoopWatcherSink;

impl WatcherSink for NoopWatcherSink {
    fn on_event(&mut self, _event: WatcherEvent) {}
}

/// Bounded non-blocking channel sink (`try_send` only) so a slow external
/// consumer never stalls `fn64-emu`.
pub struct BoundedChannelWatcherSink {
    tx: mpsc::SyncSender<WatcherEvent>,
    dropped: Arc<AtomicU64>,
}

impl BoundedChannelWatcherSink {
    pub fn bounded(capacity: usize) -> (Self, mpsc::Receiver<WatcherEvent>, Arc<AtomicU64>) {
        assert!(
            capacity > 0,
            "BoundedChannelWatcherSink capacity must be > 0"
        );
        let (tx, rx) = mpsc::sync_channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        (
            Self {
                tx,
                dropped: Arc::clone(&dropped),
            },
            rx,
            dropped,
        )
    }
}

impl WatcherSink for BoundedChannelWatcherSink {
    fn on_event(&mut self, event: WatcherEvent) {
        if self.tx.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Snapshot of live watcher state surfaced to the opt-in Debug tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatcherTelemetrySummary {
    pub watch_count: usize,
    pub current_presence: Option<RichPresenceState>,
    pub achievements_unlocked: usize,
    pub last_poll_swap: Option<u64>,
}

/// Emulation-thread driver that evaluates read-only RDRAM watches for Rich
/// Presence and achievements when `vi_swap_count()` advances.
pub struct RdramWatcherDriver {
    watches: Vec<RdramWatchSpec>,
    rich_presence: Option<Arc<dyn RichPresenceHook>>,
    achievements: Option<Arc<dyn AchievementHook>>,
    sink: Box<dyn WatcherSink>,
    previous_values: BTreeMap<String, WatchValue>,
    last_presence: Option<RichPresenceState>,
    presence_initialized: bool,
    unlocked_achievements: BTreeSet<String>,
    last_poll_swap: Option<u64>,
}

impl RdramWatcherDriver {
    pub fn try_new(
        rich_presence: Option<Arc<dyn RichPresenceHook>>,
        achievements: Option<Arc<dyn AchievementHook>>,
        sink: Box<dyn WatcherSink>,
    ) -> Result<Self, WatchError> {
        let mut merged: BTreeMap<String, RdramWatchSpec> = BTreeMap::new();
        let mut register_specs = |specs: &[RdramWatchSpec]| -> Result<(), WatchError> {
            for spec in specs {
                spec.validate()?;
                if let Some(existing) = merged.get(&spec.id) {
                    if existing != spec {
                        return Err(WatchError::DuplicateWatchId(spec.id.clone()));
                    }
                } else {
                    merged.insert(spec.id.clone(), spec.clone());
                }
            }
            Ok(())
        };

        if let Some(hook) = rich_presence.as_deref() {
            register_specs(hook.watches())?;
        }
        if let Some(hook) = achievements.as_deref() {
            register_specs(hook.watches())?;
            let mut seen_rules = BTreeSet::new();
            for rule in hook.rules() {
                if rule.id.trim().is_empty() {
                    return Err(WatchError::EmptyRuleId);
                }
                if !seen_rules.insert(rule.id.clone()) {
                    return Err(WatchError::DuplicateRuleId(rule.id.clone()));
                }
                rule.condition.validate(&rule.id, &merged)?;
            }
        }

        Ok(Self {
            watches: merged.into_values().collect(),
            rich_presence,
            achievements,
            sink,
            previous_values: BTreeMap::new(),
            last_presence: None,
            presence_initialized: false,
            unlocked_achievements: BTreeSet::new(),
            last_poll_swap: None,
        })
    }

    pub fn has_hooks(&self) -> bool {
        self.rich_presence.is_some() || self.achievements.is_some()
    }

    /// Clear prior watch samples and cached Rich Presence state on a VI
    /// swap-count regression so pre-reset values cannot synthesize bogus
    /// `ChangedFromTo` transitions, while keeping `unlocked_achievements` so
    /// each achievement id emits at most once over the driver's lifetime.
    pub fn reset_history(&mut self) {
        self.previous_values.clear();
        self.last_presence = None;
        self.presence_initialized = false;
        self.last_poll_swap = None;
    }

    pub fn summary(&self) -> WatcherTelemetrySummary {
        WatcherTelemetrySummary {
            watch_count: self.watches.len(),
            current_presence: self.last_presence.clone(),
            achievements_unlocked: self.unlocked_achievements.len(),
            last_poll_swap: self.last_poll_swap,
        }
    }

    /// Evaluate all registered watches against read-only guest RDRAM.
    ///
    /// Strictly immutable borrow (`&[u8]`): cannot mutate guest memory or timing.
    pub fn poll(&mut self, rdram: &[u8], swap_count: u64) {
        if !self.has_hooks() {
            return;
        }
        let view = RdramView::from_storage(rdram);
        let mut current: BTreeMap<String, Result<WatchValue, WatchError>> = BTreeMap::new();
        for spec in &self.watches {
            current.insert(spec.id.clone(), read_watch(view, spec));
        }

        let snapshot = RdramWatchSnapshot {
            swap_count,
            rdram: view,
            current: &current,
            previous: &self.previous_values,
        };

        if let Some(hook) = self.rich_presence.as_deref() {
            let next = hook.evaluate(&snapshot);
            if !self.presence_initialized || next != self.last_presence {
                self.presence_initialized = true;
                self.last_presence = next.clone();
                self.sink.on_event(WatcherEvent::RichPresenceUpdated(next));
            }
        }

        if let Some(hook) = self.achievements.as_deref() {
            for rule in hook.rules() {
                if self.unlocked_achievements.contains(&rule.id) {
                    continue;
                }
                if rule.condition.evaluate(&snapshot) {
                    self.unlocked_achievements.insert(rule.id.clone());
                    self.sink
                        .on_event(WatcherEvent::AchievementUnlocked(AchievementUnlock {
                            id: rule.id.clone(),
                            title: rule.title.clone(),
                            description: rule.description.clone(),
                            swap_count,
                        }));
                }
            }
            for unlock in hook.custom_unlocks(&snapshot) {
                if !unlock.id.trim().is_empty()
                    && self.unlocked_achievements.insert(unlock.id.clone())
                {
                    self.sink
                        .on_event(WatcherEvent::AchievementUnlocked(unlock));
                }
            }
        }

        self.previous_values.clear();
        for (id, res) in current {
            if let Ok(value) = res {
                self.previous_values.insert(id, value);
            }
        }
        self.last_poll_swap = Some(swap_count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_runtime::RdramViewMut;
    use sha2::{Digest, Sha256};
    use std::sync::Mutex;

    struct RecordingSink {
        events: Arc<Mutex<Vec<WatcherEvent>>>,
    }

    impl WatcherSink for RecordingSink {
        fn on_event(&mut self, event: WatcherEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    struct DemoRichPresenceHook {
        watches: Vec<RdramWatchSpec>,
    }

    impl DemoRichPresenceHook {
        fn new() -> Self {
            Self {
                watches: vec![
                    RdramWatchSpec::direct("mode", 0x8000_1000, WatchValueType::U8),
                    RdramWatchSpec::direct("score", 0x8000_1004, WatchValueType::U32),
                    RdramWatchSpec::direct(
                        "arena",
                        0x8000_1010,
                        WatchValueType::AsciiZ { max_len: 32 },
                    ),
                    RdramWatchSpec::pointer_chain(
                        "player_hp",
                        0x8000_1040,
                        vec![0x08],
                        WatchValueType::I16,
                    ),
                ],
            }
        }
    }

    impl RichPresenceHook for DemoRichPresenceHook {
        fn watches(&self) -> &[RdramWatchSpec] {
            &self.watches
        }

        fn evaluate(&self, snapshot: &RdramWatchSnapshot<'_>) -> Option<RichPresenceState> {
            let mode = snapshot.get_u64("mode")?;
            if mode == 0 {
                return Some(RichPresenceState::new("Title Screen"));
            }
            let score = snapshot.get_u64("score").unwrap_or(0);
            let arena = snapshot.get_str("arena").unwrap_or("Unknown");
            let hp = snapshot.get_i64("player_hp").unwrap_or(0);
            Some(
                RichPresenceState::new(format!("In Match — Score {score}"))
                    .with_state(format!("Arena: {arena} · HP {hp}")),
            )
        }
    }

    struct DemoAchievementHook {
        watches: Vec<RdramWatchSpec>,
        rules: Vec<AchievementRule>,
    }

    impl DemoAchievementHook {
        fn new() -> Self {
            Self {
                watches: vec![
                    RdramWatchSpec::direct("mode", 0x8000_1000, WatchValueType::U8),
                    RdramWatchSpec::direct("score", 0x8000_1004, WatchValueType::U32),
                ],
                rules: vec![
                    AchievementRule {
                        id: "first-match".to_owned(),
                        title: "Match Started".to_owned(),
                        description: "Transition from title screen into an active match."
                            .to_owned(),
                        condition: AchievementCondition::ChangedFromTo {
                            watch_id: "mode".to_owned(),
                            from: WatchValue::U8(0),
                            to: WatchValue::U8(1),
                        },
                    },
                    AchievementRule {
                        id: "high-score".to_owned(),
                        title: "High Scorer".to_owned(),
                        description: "Reach a score of at least 1000 during a match.".to_owned(),
                        condition: AchievementCondition::AllOf(vec![
                            AchievementCondition::Equals {
                                watch_id: "mode".to_owned(),
                                expected: WatchValue::U8(1),
                            },
                            AchievementCondition::UnsignedAtLeast {
                                watch_id: "score".to_owned(),
                                min: 1000,
                            },
                        ]),
                    },
                ],
            }
        }
    }

    impl AchievementHook for DemoAchievementHook {
        fn watches(&self) -> &[RdramWatchSpec] {
            &self.watches
        }

        fn rules(&self) -> &[AchievementRule] {
            &self.rules
        }
    }

    #[test]
    fn read_watch_supports_all_scalar_bit_bytes_asciiz_and_pointer_chains_without_mutating_rdram() {
        let mut rdram = vec![0u8; 0x10_000];
        {
            let mut mem = RdramViewMut::from_storage(&mut rdram);
            mem.write_u8(RdramAddr::from_offset(0x100), 0xAB);
            mem.write_u8(RdramAddr::from_offset(0x101), (-12i8) as u8);
            mem.write_u16(RdramAddr::from_offset(0x102), 0xBEEF);
            mem.write_u16(RdramAddr::from_offset(0x104), (-1234i16) as u16);
            mem.write_u32(RdramAddr::from_offset(0x108), 0xDEAD_C0DE);
            mem.write_u32(RdramAddr::from_offset(0x10C), (-98_765i32) as u32);
            mem.write_u32(RdramAddr::from_offset(0x110), 1.75f32.to_bits());
            mem.write_logical_bytes(RdramAddr::from_offset(0x120), b"Arena Alpha\0EXTRA");
            // Short NUL-terminated string near the very end of RDRAM (within RDRAM, max_len extends past end).
            mem.write_logical_bytes(RdramAddr::from_offset(0xFFF8), b"END\0");
            // Two-hop pointer chain: 0x200 -> 0x8000_0300, *(0x300 + 0x04) -> 0x8000_0400, *(0x400 + 0x08) = 42u32
            mem.write_u32(RdramAddr::from_offset(0x200), 0x8000_0300);
            mem.write_u32(RdramAddr::from_offset(0x304), 0x8000_0400);
            mem.write_u32(RdramAddr::from_offset(0x408), 42);
        }
        let before_hash: [u8; 32] = Sha256::digest(&rdram).into();
        let view = RdramView::from_storage(&rdram);

        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("u8", 0x8000_0100, WatchValueType::U8)
            ),
            Ok(WatchValue::U8(0xAB))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("i8", 0xA000_0101, WatchValueType::I8)
            ),
            Ok(WatchValue::I8(-12))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("u16", 0x0000_0102, WatchValueType::U16)
            ),
            Ok(WatchValue::U16(0xBEEF))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("i16", 0x8000_0104, WatchValueType::I16)
            ),
            Ok(WatchValue::I16(-1234))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("u32", 0x8000_0108, WatchValueType::U32)
            ),
            Ok(WatchValue::U32(0xDEAD_C0DE))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("i32", 0x8000_010C, WatchValueType::I32)
            ),
            Ok(WatchValue::I32(-98_765))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("f32", 0x8000_0110, WatchValueType::F32)
            ),
            Ok(WatchValue::F32(1.75))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("bit7", 0x8000_0100, WatchValueType::BitFlag { bit: 7 })
            ),
            Ok(WatchValue::Bool(true))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("bit6", 0x8000_0100, WatchValueType::BitFlag { bit: 6 })
            ),
            Ok(WatchValue::Bool(false))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("bytes", 0x8000_0120, WatchValueType::Bytes { len: 5 })
            ),
            Ok(WatchValue::Bytes(b"Arena".to_vec()))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct("str", 0x8000_0120, WatchValueType::AsciiZ { max_len: 32 })
            ),
            Ok(WatchValue::Text("Arena Alpha".to_owned()))
        );
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::direct(
                    "tail_str",
                    0x8000_FFF8,
                    WatchValueType::AsciiZ { max_len: 32 }
                )
            ),
            Ok(WatchValue::Text("END".to_owned()))
        );
        // Unterminated AsciiZ running past the end of RDRAM still fails loudly with OutOfBounds.
        {
            let mut tail_rdram = vec![b'A'; 0x100];
            let tail_view = RdramView::from_storage(&tail_rdram);
            assert!(matches!(
                read_watch(
                    tail_view,
                    &RdramWatchSpec::direct(
                        "unterm",
                        0x8000_00F8,
                        WatchValueType::AsciiZ { max_len: 32 }
                    )
                ),
                Err(WatchError::OutOfBounds { .. })
            ));
            tail_rdram.clear();
        }
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::pointer_chain(
                    "chain",
                    0x8000_0200,
                    vec![0x04, 0x08],
                    WatchValueType::U32
                )
            ),
            Ok(WatchValue::U32(42))
        );

        // Null pointer fails cleanly without panicking.
        assert_eq!(
            read_watch(
                view,
                &RdramWatchSpec::pointer_chain(
                    "null",
                    0x8000_0500,
                    vec![0x04],
                    WatchValueType::U32
                )
            ),
            Err(WatchError::NullPointer {
                id: "null".to_owned(),
                step: 0
            })
        );

        let after_hash: [u8; 32] = Sha256::digest(&rdram).into();
        assert_eq!(
            before_hash, after_hash,
            "read_watch must never mutate RDRAM"
        );
    }

    #[test]
    fn watch_and_condition_validation_reject_mismatched_types_widths_empty_groups_and_bad_bounds_loudly(
    ) {
        let rdram = vec![0u8; 0x1000];
        let view = RdramView::from_storage(&rdram);

        assert!(matches!(
            read_watch(
                view,
                &RdramWatchSpec::direct("bad-seg", 0x1000_0000, WatchValueType::U32)
            ),
            Err(WatchError::InvalidRdramAddress { .. })
        ));
        assert!(matches!(
            read_watch(
                view,
                &RdramWatchSpec::direct("unaligned", 0x8000_0002, WatchValueType::U32)
            ),
            Err(WatchError::UnalignedAddress { align: 4, .. })
        ));
        assert!(matches!(
            read_watch(
                view,
                &RdramWatchSpec::direct("oob", 0x8000_1000, WatchValueType::U32)
            ),
            Err(WatchError::OutOfBounds { .. })
        ));
        assert!(matches!(
            RdramWatchSpec::direct("bad-bit", 0x8000_0000, WatchValueType::BitFlag { bit: 8 })
                .validate(),
            Err(WatchError::InvalidBitIndex {
                bit: 8,
                max_bits: 8,
                ..
            })
        ));

        struct StaticAchHook {
            watches: Vec<RdramWatchSpec>,
            rules: Vec<AchievementRule>,
        }
        impl AchievementHook for StaticAchHook {
            fn watches(&self) -> &[RdramWatchSpec] {
                &self.watches
            }
            fn rules(&self) -> &[AchievementRule] {
                &self.rules
            }
        }

        // Conflicting duplicate watch ids across RP and achievement hooks fail loudly.
        let bad_dup = RdramWatcherDriver::try_new(
            Some(Arc::new(DemoRichPresenceHook::new())),
            Some(Arc::new(StaticAchHook {
                watches: vec![RdramWatchSpec::direct(
                    "mode",
                    0x8000_1000,
                    WatchValueType::U16,
                )],
                rules: vec![],
            })),
            Box::new(NoopWatcherSink),
        );
        assert!(matches!(bad_dup, Err(WatchError::DuplicateWatchId(id)) if id == "mode"));

        // Achievement rule referencing an undeclared watch fails loudly.
        let bad_ref = RdramWatcherDriver::try_new(
            None,
            Some(Arc::new(StaticAchHook {
                watches: vec![],
                rules: vec![AchievementRule {
                    id: "ghost".to_owned(),
                    title: "Ghost".to_owned(),
                    description: "Missing watch".to_owned(),
                    condition: AchievementCondition::Equals {
                        watch_id: "nonexistent".to_owned(),
                        expected: WatchValue::U8(1),
                    },
                }],
            })),
            Box::new(NoopWatcherSink),
        );
        assert!(matches!(
            bad_ref,
            Err(WatchError::UnknownWatchId { watch_id, .. }) if watch_id == "nonexistent"
        ));

        let typed_watches = vec![
            RdramWatchSpec::direct("u8_watch", 0x8000_0100, WatchValueType::U8),
            RdramWatchSpec::direct("i16_watch", 0x8000_0102, WatchValueType::I16),
            RdramWatchSpec::direct("bytes_watch", 0x8000_0110, WatchValueType::Bytes { len: 4 }),
        ];
        let check_rule = |condition: AchievementCondition| {
            RdramWatcherDriver::try_new(
                None,
                Some(Arc::new(StaticAchHook {
                    watches: typed_watches.clone(),
                    rules: vec![AchievementRule {
                        id: "r".to_owned(),
                        title: "R".to_owned(),
                        description: "D".to_owned(),
                        condition,
                    }],
                })),
                Box::new(NoopWatcherSink),
            )
        };

        // NotEquals with wrong variant (which would otherwise false-unlock on first poll!).
        assert!(matches!(
            check_rule(AchievementCondition::NotEquals {
                watch_id: "u8_watch".to_owned(),
                unexpected: WatchValue::U32(0),
            }),
            Err(WatchError::ConditionTypeMismatch { .. })
        ));
        // Equals with wrong variant.
        assert!(matches!(
            check_rule(AchievementCondition::Equals {
                watch_id: "u8_watch".to_owned(),
                expected: WatchValue::U16(1),
            }),
            Err(WatchError::ConditionTypeMismatch { .. })
        ));
        // UnsignedAtLeast on signed I16 watch.
        assert!(matches!(
            check_rule(AchievementCondition::UnsignedAtLeast {
                watch_id: "i16_watch".to_owned(),
                min: 10,
            }),
            Err(WatchError::ConditionTypeMismatch { .. })
        ));
        // BitSet bit out of watch width (bit 8 on U8 watch).
        assert!(matches!(
            check_rule(AchievementCondition::BitSet {
                watch_id: "u8_watch".to_owned(),
                bit: 8,
            }),
            Err(WatchError::InvalidBitIndex {
                bit: 8,
                max_bits: 8,
                ..
            })
        ));
        // Bytes comparison length mismatch.
        assert!(matches!(
            check_rule(AchievementCondition::Equals {
                watch_id: "bytes_watch".to_owned(),
                expected: WatchValue::Bytes(vec![1, 2]),
            }),
            Err(WatchError::ConditionBytesLengthMismatch {
                expected_len: 4,
                actual_len: 2,
                ..
            })
        ));
        // Empty AllOf and AnyOf groups fail loudly.
        assert!(matches!(
            check_rule(AchievementCondition::AllOf(vec![])),
            Err(WatchError::EmptyConditionGroup { group: "AllOf", .. })
        ));
        assert!(matches!(
            check_rule(AchievementCondition::AnyOf(vec![])),
            Err(WatchError::EmptyConditionGroup { group: "AnyOf", .. })
        ));
    }

    #[test]
    fn watcher_driver_deduplicates_rich_presence_fires_edge_achievements_once_and_resets_history() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut driver = RdramWatcherDriver::try_new(
            Some(Arc::new(DemoRichPresenceHook::new())),
            Some(Arc::new(DemoAchievementHook::new())),
            Box::new(RecordingSink {
                events: Arc::clone(&events),
            }),
        )
        .expect("valid hooks");

        let mut rdram = vec![0u8; 0x10_000];
        // Poll 1: Title screen (mode = 0).
        driver.poll(&rdram, 1);
        // Poll 2: Unchanged RDRAM must NOT emit a duplicate RichPresenceUpdated.
        driver.poll(&rdram, 2);
        assert_eq!(events.lock().unwrap().len(), 1);
        assert_eq!(
            events.lock().unwrap()[0],
            WatcherEvent::RichPresenceUpdated(Some(RichPresenceState::new("Title Screen")))
        );

        // Poll 3: Enter match (mode 0 -> 1, arena="Arena Alpha", ptr -> HP=100, score=250).
        {
            let mut mem = RdramViewMut::from_storage(&mut rdram);
            mem.write_u8(RdramAddr::from_offset(0x1000), 1);
            mem.write_u32(RdramAddr::from_offset(0x1004), 250);
            mem.write_logical_bytes(RdramAddr::from_offset(0x1010), b"Arena Alpha\0");
            mem.write_u32(RdramAddr::from_offset(0x1040), 0x8000_2000);
            mem.write_u16(RdramAddr::from_offset(0x2008), 100);
        }
        driver.poll(&rdram, 3);
        // Poll 4: Reach score 1250 -> updates Rich Presence AND unlocks `high-score`.
        {
            let mut mem = RdramViewMut::from_storage(&mut rdram);
            mem.write_u32(RdramAddr::from_offset(0x1004), 1250);
        }
        driver.poll(&rdram, 4);
        // Poll 5: Same state -> zero additional events (no duplicate unlock or RP spam).
        driver.poll(&rdram, 5);

        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 5);
        assert_eq!(
            recorded[1],
            WatcherEvent::RichPresenceUpdated(Some(
                RichPresenceState::new("In Match — Score 250")
                    .with_state("Arena: Arena Alpha · HP 100")
            ))
        );
        assert_eq!(
            recorded[2],
            WatcherEvent::AchievementUnlocked(AchievementUnlock {
                id: "first-match".to_owned(),
                title: "Match Started".to_owned(),
                description: "Transition from title screen into an active match.".to_owned(),
                swap_count: 3,
            })
        );
        assert_eq!(
            recorded[3],
            WatcherEvent::RichPresenceUpdated(Some(
                RichPresenceState::new("In Match — Score 1250")
                    .with_state("Arena: Arena Alpha · HP 100")
            ))
        );
        assert_eq!(
            recorded[4],
            WatcherEvent::AchievementUnlocked(AchievementUnlock {
                id: "high-score".to_owned(),
                title: "High Scorer".to_owned(),
                description: "Reach a score of at least 1000 during a match.".to_owned(),
                swap_count: 4,
            })
        );

        let summary = driver.summary();
        assert_eq!(summary.watch_count, 4);
        assert_eq!(summary.achievements_unlocked, 2);
        assert_eq!(summary.last_poll_swap, Some(5));

        let presence = summary.current_presence.expect("active presence");
        let ipc = presence.to_discord_activity_json(4242, "nonce-1");
        assert_eq!(ipc["cmd"], "SET_ACTIVITY");
        assert_eq!(ipc["args"]["pid"], 4242);
        assert_eq!(ipc["args"]["activity"]["details"], "In Match — Score 1250");
        assert_eq!(
            ipc["args"]["activity"]["state"],
            "Arena: Arena Alpha · HP 100"
        );
        assert_eq!(ipc["nonce"], "nonce-1");

        // Regression reset clears prior samples so a first post-reset poll with mode=1
        // neither synthesizes a bogus `0 -> 1` ChangedFromTo unlock nor re-emits
        // already-unlocked achievements (`high-score`).
        driver.reset_history();
        assert_eq!(driver.summary().last_poll_swap, None);
        assert_eq!(driver.summary().achievements_unlocked, 2);
        events.lock().unwrap().clear();
        driver.poll(&rdram, 1);
        let post_reset = events.lock().unwrap().clone();
        assert!(
            !post_reset
                .iter()
                .any(|e| matches!(e, WatcherEvent::AchievementUnlocked(_))),
            "reset_history must not re-emit already-unlocked achievements or synthesize stale edges"
        );
    }

    #[test]
    fn bounded_channel_sink_never_blocks_when_consumer_is_full() {
        let (mut sink, rx, dropped) = BoundedChannelWatcherSink::bounded(1);
        sink.on_event(WatcherEvent::RichPresenceUpdated(Some(
            RichPresenceState::new("First"),
        )));
        sink.on_event(WatcherEvent::RichPresenceUpdated(Some(
            RichPresenceState::new("Second (dropped)"),
        )));
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(
            rx.try_recv().unwrap(),
            WatcherEvent::RichPresenceUpdated(Some(RichPresenceState::new("First")))
        );
    }

    #[test]
    fn dual_run_determinism_smoke_input_visualizer_and_watchers_preserve_rdram_and_timing() {
        use fn64_abi::{
            advance_virtual_time, boot_thread0, configure_tv_type, last_committed_controller_poll,
            next_device_deadline, osContGetReadData_recomp, osContInit_recomp,
            osContStartReadData_recomp, osCreateMesgQueue_recomp, osInitialize_recomp,
            osRecvMesg_recomp, osSetEventMesg_recomp, osViSetMode_recomp, osViSwapBuffer_recomp,
            run_one_step, set_controller_port_state, set_render_backend, sim_time,
            simulation_state_digest, vi_swap_count, AuthoritativeControllerInput, RecompContext,
        };
        use fn64_render::{RenderBackend, RenderConfig};
        use fn64_render_reference::ReferenceBackend;
        use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
        use fn64_runtime::{
            bounded_input_loopback, ContInput, ControllerPollOrdinal, ControllerPort,
            ControllerPortSet, InputBundle, NetplaySessionId, PortState, TvType,
        };
        use std::cell::Cell;
        use std::num::NonZeroUsize;

        const VI_Q: u32 = 0x0000_0200;
        const VI_BUF: u32 = 0x0000_0240;
        const SI_Q: u32 = 0x0000_0280;
        const SI_BUF: u32 = 0x0000_02C0;
        const VI_MODE: u32 = 0x0000_0300;
        const CONT_PATTERN: u32 = 0x0000_0380;
        const CONT_STATUS: u32 = 0x0000_0390;
        const CONT_PADS: u32 = 0x0000_03C0;
        const FB_ADDR: u32 = 0x0000_4000;
        const SYNTH_POLLS: u64 = 8;
        const TEST_SESSION: NetplaySessionId = NetplaySessionId::from_bytes(*b"FN64STAGE7ATEST1");

        thread_local! {
            static SYNTH_DONE: Cell<u64> = const { Cell::new(0) };
        }

        fn kseg0(off: u32) -> u64 {
            0xFFFF_FFFF_8000_0000u64 | u64::from(off)
        }

        fn ctx0() -> RecompContext {
            RecompContext::zeroed()
        }

        unsafe extern "C" fn synth_entry(rdram: *mut u8, _ctx: *mut RecompContext) {
            let mut init_os = ctx0();
            osInitialize_recomp(rdram, &mut init_os);

            for (q, buf, ev, msg) in [
                (VI_Q, VI_BUF, fn64_runtime::executor::OS_EVENT_VI, 0x11u32),
                (SI_Q, SI_BUF, 5u32, 0x22u32),
            ] {
                let mut c = ctx0();
                c.r4 = kseg0(q);
                c.r5 = kseg0(buf);
                c.r6 = 4;
                osCreateMesgQueue_recomp(rdram, &mut c);
                let mut c = ctx0();
                c.r4 = u64::from(ev);
                c.r5 = kseg0(q);
                c.r6 = u64::from(msg);
                osSetEventMesg_recomp(rdram, &mut c);
            }

            {
                let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
                let mut view = RdramViewMut::from_storage(slice);
                let words: [(u32, u32); 15] = [
                    (0x00, 2),
                    (0x04, 0x0000_320E),
                    (0x08, 32),
                    (0x0C, 0x03E5_2239),
                    (0x10, 0x0000_020D),
                    (0x14, 0x0000_0C15),
                    (0x18, 0x0C15_0C15),
                    (0x1C, 0x006C_02EC),
                    (0x20, 0x0000_0200),
                    (0x24, 0),
                    (0x28, 64),
                    (0x2C, 0x0000_0400),
                    (0x30, 0x0025_01FF),
                    (0x34, 0x000E_0204),
                    (0x38, 0x0000_0200),
                ];
                for (off, val) in words {
                    view.write_u32(RdramAddr::from_offset(VI_MODE + off), val);
                }
            }
            let mut vi = ctx0();
            vi.r4 = kseg0(VI_MODE);
            osViSetMode_recomp(rdram, &mut vi);

            let mut init = ctx0();
            init.r4 = kseg0(SI_Q);
            init.r5 = kseg0(CONT_PATTERN);
            init.r6 = kseg0(CONT_STATUS);
            osContInit_recomp(rdram, &mut init);

            for poll in 0..SYNTH_POLLS {
                let mut sr = ctx0();
                sr.r4 = kseg0(SI_Q);
                osContStartReadData_recomp(rdram, &mut sr);
                let mut recv = ctx0();
                recv.r4 = kseg0(SI_Q);
                recv.r6 = 1;
                osRecvMesg_recomp(rdram, &mut recv);

                let mut gr = ctx0();
                gr.r4 = kseg0(CONT_PADS);
                osContGetReadData_recomp(rdram, &mut gr);

                {
                    let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
                    let mut view = RdramViewMut::from_storage(slice);
                    if poll >= 2 {
                        view.write_u8(RdramAddr::from_offset(0x1000), 1);
                        view.write_u32(RdramAddr::from_offset(0x1004), (poll as u32) * 250);
                        view.write_logical_bytes(RdramAddr::from_offset(0x1010), b"Arena Alpha\0");
                        view.write_u32(RdramAddr::from_offset(0x1040), 0x8000_2000);
                        view.write_u16(RdramAddr::from_offset(0x2008), 100 - (poll as u16) * 5);
                    }
                }

                let mut swap = ctx0();
                swap.r4 = kseg0(FB_ADDR);
                osViSwapBuffer_recomp(rdram, &mut swap);

                SYNTH_DONE.set(poll + 1);
                let mut vi_recv = ctx0();
                vi_recv.r4 = kseg0(VI_Q);
                vi_recv.r6 = 1;
                osRecvMesg_recomp(rdram, &mut vi_recv);
            }
        }

        struct RunOutcome {
            digest: [u8; 32],
            rdram_sha256: [u8; 32],
            emulated_cycles: u64,
            swaps: u64,
            events: Vec<WatcherEvent>,
            rendered_frames: usize,
            visualized_buttons: Vec<u16>,
        }

        fn execute(enable_stage7a: bool) -> RunOutcome {
            std::thread::spawn(move || {
                SYNTH_DONE.set(0);

                let rdram = vec![0u8; DEFAULT_RDRAM_SIZE].leak();
                configure_tv_type(TvType::Ntsc);
                let mut backend = ReferenceBackend::new();
                backend.create(&RenderConfig::ntsc(32, 16)).unwrap();
                set_render_backend(Box::new(backend), rdram.len());
                set_controller_port_state(0, PortState::StandardControllerNoPak);
                for p in 1..4 {
                    set_controller_port_state(p, PortState::Absent);
                }

                let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
                let (ingress, broker) = bounded_input_loopback(
                    TEST_SESSION,
                    ports,
                    NonZeroUsize::new(16).unwrap(),
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap();
                for poll in 0..SYNTH_POLLS {
                    let input = ContInput {
                        button: if poll % 2 == 0 {
                            0x8000
                        } else {
                            0x4000 | 0x2000
                        },
                        stick_x: ((poll as i8) * 10).wrapping_sub(30),
                        stick_y: (poll as i8) * 8,
                    };
                    let bundle = InputBundle::try_new(
                        TEST_SESSION,
                        ControllerPollOrdinal::new(poll),
                        [(ControllerPort::PORT_1, input)],
                    )
                    .unwrap();
                    ingress.try_submit(bundle).unwrap();
                }
                let gate = AuthoritativeControllerInput::install(
                    Box::new(broker),
                    TEST_SESSION,
                    ports,
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap();

                let recorded_events = Arc::new(Mutex::new(Vec::new()));
                let mut watcher = enable_stage7a.then(|| {
                    RdramWatcherDriver::try_new(
                        Some(Arc::new(DemoRichPresenceHook::new())),
                        Some(Arc::new(DemoAchievementHook::new())),
                        Box::new(RecordingSink {
                            events: Arc::clone(&recorded_events),
                        }),
                    )
                    .unwrap()
                });
                let mut ui_overlay = enable_stage7a.then(fn64_ui::Overlay::new);
                let mut rendered_frames = 0usize;
                let mut visualized_buttons = Vec::new();
                let mut last_swap = 0u64;

                unsafe {
                    boot_thread0(rdram.as_mut_ptr(), rdram.len(), synth_entry, 1, 10);
                }

                for _ in 0..50_000 {
                    if run_one_step() {
                        continue;
                    }
                    let swaps = vi_swap_count();
                    if swaps > last_swap {
                        last_swap = swaps;
                        if let Some(driver) = watcher.as_mut() {
                            let before_poll: [u8; 32] = Sha256::digest(&rdram).into();
                            driver.poll(&rdram, swaps);
                            let after_poll: [u8; 32] = Sha256::digest(&rdram).into();
                            assert_eq!(
                                before_poll, after_poll,
                                "watcher poll at swap {swaps} must not mutate guest RDRAM"
                            );
                        }
                        if let Some(overlay) = ui_overlay.as_mut() {
                            // Sample the exact authoritative SI poll the guest consumed.
                            let pad = last_committed_controller_poll()
                                .expect("committed controller poll before swap")
                                .bundle
                                .input(ControllerPort::PORT_1)
                                .expect("P1 input in committed bundle");
                            visualized_buttons.push(pad.button);
                            let snap = fn64_ui::UiSnapshot {
                                input_visualizer: Some(fn64_ui::InputVisualizerSnapshot {
                                    position: fn64_ui::InputVisualizerPosition::BottomLeft,
                                    state: fn64_ui::ControllerVisualizerState::from_raw(
                                        pad.button,
                                        pad.stick_x,
                                        pad.stick_y,
                                    ),
                                }),
                                ..fn64_ui::UiSnapshot::default()
                            };
                            let mut frame = overlay.run_frame((640, 480), 1.0, &snap);
                            frame.full_output.textures_delta.clear();
                            assert!(frame.commands.is_empty());
                            if swaps >= 2 {
                                assert!(!frame.full_output.shapes.is_empty());
                            }
                            rendered_frames += 1;
                        }
                    }
                    if SYNTH_DONE.get() >= SYNTH_POLLS && vi_swap_count() >= SYNTH_POLLS {
                        if let Some(vi_deadline) = fn64_abi::next_vi_deadline() {
                            assert_eq!(
                                advance_virtual_time(vi_deadline).controller_input_wait(),
                                None
                            );
                        }
                        while run_one_step() {}
                        break;
                    }
                    let deadline = next_device_deadline().expect("next device deadline");
                    assert_eq!(advance_virtual_time(deadline).controller_input_wait(), None);
                }

                assert_eq!(SYNTH_DONE.get(), SYNTH_POLLS);
                let digest = *simulation_state_digest().expect("state digest").as_bytes();
                let rdram_sha256: [u8; 32] = Sha256::digest(&rdram).into();
                let emulated_cycles = sim_time();
                let swaps = vi_swap_count();
                drop(gate);

                let events = recorded_events.lock().unwrap().clone();
                RunOutcome {
                    digest,
                    rdram_sha256,
                    emulated_cycles,
                    swaps,
                    events,
                    rendered_frames,
                    visualized_buttons,
                }
            })
            .join()
            .expect("synthetic guest thread must not panic")
        }

        let baseline = execute(false);
        let with_stage7a = execute(true);

        assert_eq!(
            baseline.digest, with_stage7a.digest,
            "Stage 7a input visualizer + RDRAM watchers must leave SimulationStateDigest byte-identical"
        );
        assert_eq!(
            baseline.rdram_sha256, with_stage7a.rdram_sha256,
            "Stage 7a must leave guest RDRAM byte-identical"
        );
        assert_eq!(
            baseline.emulated_cycles, with_stage7a.emulated_cycles,
            "Stage 7a must not perturb guest emulated timing"
        );
        assert_eq!(baseline.swaps, with_stage7a.swaps);
        assert_eq!(with_stage7a.rendered_frames, baseline.swaps as usize);
        assert!(with_stage7a.visualized_buttons.contains(&0x8000));
        assert!(with_stage7a.visualized_buttons.contains(&(0x4000 | 0x2000)));

        // Verify live Rich Presence transitions and edge-triggered achievements fired.
        assert!(with_stage7a.events.iter().any(|e| matches!(
            e,
            WatcherEvent::RichPresenceUpdated(Some(rp)) if rp.details == "Title Screen"
        )));
        assert!(with_stage7a.events.iter().any(|e| matches!(
            e,
            WatcherEvent::RichPresenceUpdated(Some(rp)) if rp.details.starts_with("In Match — Score ")
        )));
        let unlocked_ids: Vec<&str> = with_stage7a
            .events
            .iter()
            .filter_map(|e| match e {
                WatcherEvent::AchievementUnlocked(a) => Some(a.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(unlocked_ids, vec!["first-match", "high-score"]);
    }
}
