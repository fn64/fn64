//! Interactive RDRAM memory diffing, iterative candidate narrowing, and live
//! watch snapshot comparison.
//!
//! All reads respect [`RdramLayout`] (`WordNative` via `fn64_runtime::RdramView`
//! or flat `BigEndian`) and fail loudly on out-of-bounds, unaligned, or invalid
//! inputs.

use crate::{
    encode_hex, hex32, inspect_rdram_watches, physical_offset, read_logical_bytes, InspectError,
    RdramLayout, WatchSpec, WordDiffEntry,
};
use fn64_runtime::{RdramAddr, RdramView};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const RDRAM_DIFF_SCHEMA_V1: &str = "fn64.inspect.rdram-diff.v1";
pub const WATCH_SNAPSHOT_DIFF_SCHEMA_V1: &str = "fn64.inspect.watch-snapshot-diff.v1";
pub const CANDIDATE_SET_SCHEMA_V1: &str = "fn64.inspect.candidate-set.v1";

/// Lossless on-disk candidate address set emitted by `rdram-diff --candidates-out`
/// and consumed by `--candidates-in`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateSetFile {
    pub schema: String,
    pub layout: RdramLayout,
    pub value_type: ScanValueType,
    pub total_matches: usize,
    pub truncated: bool,
    pub addrs_hex: Vec<String>,
}

pub const DEFAULT_DIFF_LIMIT: usize = 256;
pub const MAX_DIFF_LIMIT: usize = 4_096;
pub const MAX_CANDIDATE_SET_LEN: usize = 262_144;
pub const MAX_WATCH_SCAN_BYTES: usize = 65_536;

/// Numeric element width and interpretation for interactive RDRAM scans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScanValueType {
    U8,
    U16,
    #[default]
    U32,
    I16,
    I32,
    F32,
}

impl ScanValueType {
    pub const fn byte_width(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
        }
    }

    pub const fn alignment(self) -> usize {
        self.byte_width()
    }

    pub const fn bit_mask(self) -> u32 {
        match self {
            Self::U8 => 0x0000_00FF,
            Self::U16 | Self::I16 => 0x0000_FFFF,
            Self::U32 | Self::I32 | Self::F32 => 0xFFFF_FFFF,
        }
    }
}

/// Filter predicate applied across two RDRAM states (or a single state for
/// `Equals` / `InRange`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum DiffPredicate {
    Changed,
    Unchanged,
    Increased,
    Decreased,
    Delta {
        delta: f64,
        #[serde(default)]
        tolerance: f64,
    },
    Equals {
        value: f64,
        #[serde(default)]
        tolerance: f64,
    },
    InRange {
        min: f64,
        max: f64,
    },
    BitmaskChanged {
        mask: u32,
    },
}

impl<'de> Deserialize<'de> for DiffPredicate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let mut map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let kind_val = map
            .remove("kind")
            .ok_or_else(|| D::Error::missing_field("kind"))?;
        let kind = kind_val
            .as_str()
            .ok_or_else(|| D::Error::custom("predicate `kind` must be a string"))?;

        let check_empty = |m: &serde_json::Map<String, serde_json::Value>| -> Result<(), D::Error> {
            if let Some((unknown, _)) = m.iter().next() {
                return Err(D::Error::custom(format!(
                    "unknown field `{unknown}` for predicate kind `{kind}`"
                )));
            }
            Ok(())
        };

        let take_tolerance = |m: &mut serde_json::Map<String, serde_json::Value>| {
            let Some(value) = m.remove("tolerance") else {
                return Ok(0.0);
            };
            value.as_f64().filter(|&n| n >= 0.0).ok_or_else(|| {
                D::Error::custom("predicate tolerance must be a non-negative number")
            })
        };

        match kind {
            "changed" => {
                check_empty(&map)?;
                Ok(Self::Changed)
            }
            "unchanged" => {
                check_empty(&map)?;
                Ok(Self::Unchanged)
            }
            "increased" => {
                check_empty(&map)?;
                Ok(Self::Increased)
            }
            "decreased" => {
                check_empty(&map)?;
                Ok(Self::Decreased)
            }
            "delta" => {
                let delta_val = map
                    .remove("delta")
                    .ok_or_else(|| D::Error::missing_field("delta"))?;
                let delta: f64 = serde_json::from_value(delta_val).map_err(D::Error::custom)?;
                let tolerance = take_tolerance(&mut map)?;
                check_empty(&map)?;
                Ok(Self::Delta { delta, tolerance })
            }
            "equals" => {
                let value_val = map
                    .remove("value")
                    .ok_or_else(|| D::Error::missing_field("value"))?;
                let value: f64 = serde_json::from_value(value_val).map_err(D::Error::custom)?;
                let tolerance = take_tolerance(&mut map)?;
                check_empty(&map)?;
                Ok(Self::Equals { value, tolerance })
            }
            "in-range" => {
                let min_val = map
                    .remove("min")
                    .ok_or_else(|| D::Error::missing_field("min"))?;
                let max_val = map
                    .remove("max")
                    .ok_or_else(|| D::Error::missing_field("max"))?;
                let min: f64 = serde_json::from_value(min_val).map_err(D::Error::custom)?;
                let max: f64 = serde_json::from_value(max_val).map_err(D::Error::custom)?;
                check_empty(&map)?;
                Ok(Self::InRange { min, max })
            }
            "bitmask-changed" => {
                let mask_val = map
                    .remove("mask")
                    .ok_or_else(|| D::Error::missing_field("mask"))?;
                let mask = mask_val
                    .as_f64()
                    .filter(|n| n.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(n))
                    .ok_or_else(|| {
                        D::Error::custom("predicate mask must be a positive u32 integer")
                    })? as u32;
                check_empty(&map)?;
                Ok(Self::BitmaskChanged { mask })
            }
            other => Err(D::Error::custom(format!(
                "unknown predicate kind `{other}`"
            ))),
        }
    }
}

impl DiffPredicate {
    pub fn validate(&self, value_type: ScanValueType) -> Result<(), InspectError> {
        match *self {
            Self::Changed | Self::Unchanged | Self::Increased | Self::Decreased => Ok(()),
            Self::Delta { delta, tolerance } => {
                if !delta.is_finite() || !tolerance.is_finite() || tolerance < 0.0 {
                    return Err(InspectError::InvalidArgument(
                        "delta predicate requires finite delta and non-negative finite tolerance"
                            .to_owned(),
                    ));
                }
                Ok(())
            }
            Self::Equals { value, tolerance } => {
                if !value.is_finite() || !tolerance.is_finite() || tolerance < 0.0 {
                    return Err(InspectError::InvalidArgument(
                        "equals predicate requires finite value and non-negative finite tolerance"
                            .to_owned(),
                    ));
                }
                Ok(())
            }
            Self::InRange { min, max } => {
                if !min.is_finite() || !max.is_finite() || min > max {
                    return Err(InspectError::InvalidArgument(
                        "in-range predicate requires finite bounds with min <= max".to_owned(),
                    ));
                }
                Ok(())
            }
            Self::BitmaskChanged { mask } => {
                if mask == 0 {
                    return Err(InspectError::InvalidArgument(
                        "bitmask-changed predicate requires non-zero mask".to_owned(),
                    ));
                }
                let allowed = value_type.bit_mask();
                if (mask & !allowed) != 0 {
                    return Err(InspectError::InvalidArgument(format!(
                        "bitmask-changed mask {mask:#x} has bits outside {value_type:?} width (max {allowed:#x})"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// Decoded typed value with raw bit pattern preserved so non-finite floats
/// still round-trip deterministically in JSON.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecodedScanValue {
    pub value_type: ScanValueType,
    pub raw_bits: u32,
    pub numeric: Option<f64>,
}

impl DecodedScanValue {
    pub fn hex_string(self) -> String {
        match self.value_type.byte_width() {
            1 => format!("0x{:02x}", self.raw_bits & 0xFF),
            2 => format!("0x{:04x}", self.raw_bits & 0xFFFF),
            _ => format!("0x{:08x}", self.raw_bits),
        }
    }
}

pub fn validate_rdram_layout_len(rdram: &[u8], layout: RdramLayout) -> Result<(), InspectError> {
    let physical_len = fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
    if rdram.len() > physical_len {
        return Err(InspectError::InvalidArgument(format!(
            "RDRAM snapshot has {} bytes, exceeding the physical limit of {physical_len}; supply only physical RDRAM",
            rdram.len()
        )));
    }
    if layout == RdramLayout::WordNative && !rdram.len().is_multiple_of(4) {
        return Err(InspectError::UnalignedRdramLength {
            rdram_len: rdram.len(),
        });
    }
    Ok(())
}

/// Read one naturally-aligned [`ScanValueType`] at physical offset `phys`.
pub fn read_scan_value(
    rdram: &[u8],
    phys: usize,
    value_type: ScanValueType,
    layout: RdramLayout,
) -> Result<DecodedScanValue, InspectError> {
    validate_rdram_layout_len(rdram, layout)?;
    let width = value_type.byte_width();
    let align = value_type.alignment();
    if !phys.is_multiple_of(align) {
        return Err(InspectError::Unaligned {
            addr: phys as u32,
            align: align as u32,
        });
    }
    if phys.checked_add(width).is_none_or(|end| end > rdram.len()) {
        return Err(InspectError::OutOfBounds {
            addr: phys as u32,
            len: width,
            rdram_len: rdram.len(),
        });
    }

    let raw_bits: u32 = match (layout, value_type) {
        (RdramLayout::WordNative, ScanValueType::U8) => {
            u32::from(RdramView::from_storage(rdram).read_u8(RdramAddr::from_offset(phys as u32)))
        }
        (RdramLayout::WordNative, ScanValueType::U16 | ScanValueType::I16) => {
            u32::from(RdramView::from_storage(rdram).read_u16(RdramAddr::from_offset(phys as u32)))
        }
        (RdramLayout::WordNative, ScanValueType::U32 | ScanValueType::I32 | ScanValueType::F32) => {
            RdramView::from_storage(rdram).read_u32(RdramAddr::from_offset(phys as u32))
        }
        (RdramLayout::BigEndian, ScanValueType::U8) => u32::from(rdram[phys]),
        (RdramLayout::BigEndian, ScanValueType::U16 | ScanValueType::I16) => u32::from(
            u16::from_be_bytes(rdram[phys..phys + 2].try_into().unwrap()),
        ),
        (RdramLayout::BigEndian, ScanValueType::U32 | ScanValueType::I32 | ScanValueType::F32) => {
            u32::from_be_bytes(rdram[phys..phys + 4].try_into().unwrap())
        }
    };

    let numeric = match value_type {
        ScanValueType::U8 => Some(f64::from(raw_bits & 0xFF)),
        ScanValueType::U16 => Some(f64::from(raw_bits & 0xFFFF)),
        ScanValueType::U32 => Some(f64::from(raw_bits)),
        ScanValueType::I16 => Some(f64::from((raw_bits as u16) as i16)),
        ScanValueType::I32 => Some(f64::from(raw_bits as i32)),
        ScanValueType::F32 => {
            let f = f32::from_bits(raw_bits);
            f.is_finite().then_some(f64::from(f))
        }
    };

    Ok(DecodedScanValue {
        value_type,
        raw_bits,
        numeric,
    })
}

fn predicate_matches(
    before: DecodedScanValue,
    after: DecodedScanValue,
    predicate: &DiffPredicate,
) -> bool {
    match *predicate {
        DiffPredicate::Changed => before.raw_bits != after.raw_bits,
        DiffPredicate::Unchanged => before.raw_bits == after.raw_bits,
        DiffPredicate::Increased => match (before.numeric, after.numeric) {
            (Some(b), Some(a)) => a > b,
            _ => false,
        },
        DiffPredicate::Decreased => match (before.numeric, after.numeric) {
            (Some(b), Some(a)) => a < b,
            _ => false,
        },
        DiffPredicate::Delta { delta, tolerance } => match (before.numeric, after.numeric) {
            (Some(b), Some(a)) => ((a - b) - delta).abs() <= tolerance,
            _ => false,
        },
        DiffPredicate::Equals { value, tolerance } => match after.numeric {
            Some(a) => (a - value).abs() <= tolerance,
            None => false,
        },
        DiffPredicate::InRange { min, max } => match after.numeric {
            Some(a) => a >= min && a <= max,
            None => false,
        },
        DiffPredicate::BitmaskChanged { mask } => ((before.raw_bits ^ after.raw_bits) & mask) != 0,
    }
}

/// Query parameters for [`diff_rdram_snapshots`].
#[derive(Debug, Clone, PartialEq)]
pub struct RdramDiffQuery<'a> {
    pub before_snapshot_id: &'a str,
    pub after_snapshot_id: &'a str,
    pub start_addr: u32,
    pub len: Option<usize>,
    pub value_type: ScanValueType,
    pub predicate: DiffPredicate,
    pub candidates: Option<&'a [u32]>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RdramDiffEntry {
    pub addr_hex: String,
    pub before_hex: String,
    pub after_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RdramDiffReport {
    pub schema: String,
    pub layout: RdramLayout,
    pub before_snapshot_id: String,
    pub after_snapshot_id: String,
    pub value_type: ScanValueType,
    pub predicate: DiffPredicate,
    pub range_start_hex: String,
    pub range_len: usize,
    pub total_matches: usize,
    pub truncated: bool,
    pub limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_set_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_set_count: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub candidate_set_truncated: bool,
    pub matches: Vec<RdramDiffEntry>,
}

/// Output of [`diff_rdram_snapshots`] including all matched addresses (bounded
/// by [`MAX_CANDIDATE_SET_LEN`]) for iterative refinement.
#[derive(Debug, Clone, PartialEq)]
pub struct RdramDiffOutcome {
    pub report: RdramDiffReport,
    pub matched_addrs: Vec<u32>,
    pub matched_addrs_truncated: bool,
}

pub fn diff_rdram_snapshots(
    before_rdram: &[u8],
    after_rdram: &[u8],
    layout: RdramLayout,
    query: &RdramDiffQuery<'_>,
) -> Result<RdramDiffOutcome, InspectError> {
    validate_rdram_layout_len(before_rdram, layout)?;
    validate_rdram_layout_len(after_rdram, layout)?;
    query.predicate.validate(query.value_type)?;

    if query.limit == 0 || query.limit > MAX_DIFF_LIMIT {
        return Err(InspectError::InvalidArgument(format!(
            "diff limit {} must be in 1..={MAX_DIFF_LIMIT}",
            query.limit
        )));
    }
    if before_rdram.len() != after_rdram.len() {
        return Err(InspectError::InvalidArgument(format!(
            "snapshot RDRAM lengths differ: before={} bytes, after={} bytes",
            before_rdram.len(),
            after_rdram.len()
        )));
    }

    let width = query.value_type.byte_width();
    let align = query.value_type.alignment();
    let rdram_len = before_rdram.len();

    let mut matches = Vec::new();
    let mut matched_addrs = Vec::new();
    let mut matched_addrs_truncated = false;
    let mut total_matches = 0usize;

    let (range_start_hex, range_len) = if let Some(candidates) = query.candidates {
        let unique: std::collections::BTreeSet<u32> = candidates.iter().copied().collect();
        for addr in &unique {
            let addr = *addr;
            let phys = physical_offset(addr).ok_or(InspectError::OutOfBounds {
                addr,
                len: width,
                rdram_len,
            })?;
            let before_val = read_scan_value(before_rdram, phys, query.value_type, layout)?;
            let after_val = read_scan_value(after_rdram, phys, query.value_type, layout)?;
            if predicate_matches(before_val, after_val, &query.predicate) {
                total_matches += 1;
                if matched_addrs.len() < MAX_CANDIDATE_SET_LEN {
                    matched_addrs.push(addr);
                } else {
                    matched_addrs_truncated = true;
                }
                if matches.len() < query.limit {
                    let delta = match (before_val.numeric, after_val.numeric) {
                        (Some(b), Some(a)) => Some(a - b),
                        _ => None,
                    };
                    matches.push(RdramDiffEntry {
                        addr_hex: hex32(addr),
                        before_hex: before_val.hex_string(),
                        after_hex: after_val.hex_string(),
                        before_value: before_val.numeric,
                        after_value: after_val.numeric,
                        delta,
                    });
                }
            }
        }
        let start_hex = unique
            .first()
            .copied()
            .map(hex32)
            .unwrap_or_else(|| hex32(0));
        (start_hex, unique.len().saturating_mul(width))
    } else {
        let start_phys = physical_offset(query.start_addr).ok_or(InspectError::OutOfBounds {
            addr: query.start_addr,
            len: query.len.unwrap_or(width),
            rdram_len,
        })?;
        let scan_len = query
            .len
            .unwrap_or_else(|| rdram_len.saturating_sub(start_phys));
        if scan_len < width {
            return Err(InspectError::InvalidArgument(format!(
                "scan length {scan_len} is smaller than element width {width}"
            )));
        }
        let end_phys = start_phys
            .checked_add(scan_len)
            .filter(|&end| end <= rdram_len)
            .ok_or(InspectError::OutOfBounds {
                addr: query.start_addr,
                len: scan_len,
                rdram_len,
            })?;
        if !start_phys.is_multiple_of(align) {
            return Err(InspectError::Unaligned {
                addr: query.start_addr,
                align: align as u32,
            });
        }

        let base_high = query.start_addr & 0xFF00_0000;
        let mut phys = start_phys;
        while phys + width <= end_phys {
            let before_val = read_scan_value(before_rdram, phys, query.value_type, layout)?;
            let after_val = read_scan_value(after_rdram, phys, query.value_type, layout)?;
            if predicate_matches(before_val, after_val, &query.predicate) {
                let addr = base_high | (phys as u32);
                total_matches += 1;
                if matched_addrs.len() < MAX_CANDIDATE_SET_LEN {
                    matched_addrs.push(addr);
                } else {
                    matched_addrs_truncated = true;
                }
                if matches.len() < query.limit {
                    let delta = match (before_val.numeric, after_val.numeric) {
                        (Some(b), Some(a)) => Some(a - b),
                        _ => None,
                    };
                    matches.push(RdramDiffEntry {
                        addr_hex: hex32(addr),
                        before_hex: before_val.hex_string(),
                        after_hex: after_val.hex_string(),
                        before_value: before_val.numeric,
                        after_value: after_val.numeric,
                        delta,
                    });
                }
            }
            phys += align;
        }
        (hex32(query.start_addr), scan_len)
    };

    let report = RdramDiffReport {
        schema: RDRAM_DIFF_SCHEMA_V1.to_owned(),
        layout,
        before_snapshot_id: query.before_snapshot_id.to_owned(),
        after_snapshot_id: query.after_snapshot_id.to_owned(),
        value_type: query.value_type,
        predicate: query.predicate.clone(),
        range_start_hex,
        range_len,
        total_matches,
        truncated: total_matches > matches.len(),
        limit: query.limit,
        candidate_set_id: None,
        candidate_set_count: None,
        candidate_set_truncated: false,
        matches,
    };

    Ok(RdramDiffOutcome {
        report,
        matched_addrs,
        matched_addrs_truncated,
    })
}

/// Intended `TitlePlugin` hook category for a labeled RDRAM watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WatchRole {
    RichPresence,
    Achievement,
    AudioTrack,
    Camera,
    Hud,
    Interpolation,
    #[default]
    Custom,
}

pub(crate) fn validate_watch_scan_bytes(watches: &[NamedWatch]) -> Result<(), InspectError> {
    let mut remaining = MAX_WATCH_SCAN_BYTES;
    for watch in watches {
        remaining = remaining.checked_sub(watch.len).ok_or_else(|| {
            InspectError::InvalidArgument(format!(
                "selected watch ranges exceed the scan budget of {MAX_WATCH_SCAN_BYTES} bytes per snapshot"
            ))
        })?;
    }
    Ok(())
}

/// Named watch registered inside an interactive inspection session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedWatch {
    pub label: String,
    pub addr: u32,
    pub len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_type: Option<ScanValueType>,
    #[serde(default)]
    pub role: WatchRole,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchSnapshotDiffEntry {
    pub label: String,
    pub role: WatchRole,
    pub addr_hex: String,
    pub len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_type: Option<ScanValueType>,
    pub changed_bytes: usize,
    pub before_sha256_hex: String,
    pub after_sha256_hex: String,
    pub before_hex: String,
    pub after_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_value: Option<f64>,
    pub word_diffs: Vec<WordDiffEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchSnapshotDiffReport {
    pub schema: String,
    pub layout: RdramLayout,
    pub before_snapshot_id: String,
    pub after_snapshot_id: String,
    pub before_frame: u64,
    pub after_frame: u64,
    pub changed_watch_count: usize,
    pub entries: Vec<WatchSnapshotDiffEntry>,
}

#[allow(clippy::too_many_arguments)]
pub fn diff_named_watches(
    before_snapshot_id: &str,
    before_frame: u64,
    before_rdram: &[u8],
    after_snapshot_id: &str,
    after_frame: u64,
    after_rdram: &[u8],
    watches: &[NamedWatch],
    layout: RdramLayout,
) -> Result<WatchSnapshotDiffReport, InspectError> {
    validate_rdram_layout_len(before_rdram, layout)?;
    validate_rdram_layout_len(after_rdram, layout)?;

    validate_watch_scan_bytes(watches)?;
    let specs: Vec<WatchSpec> = watches
        .iter()
        .map(|w| WatchSpec {
            addr: w.addr,
            len: w.len,
            label: Some(w.label.clone()),
        })
        .collect();
    let base = inspect_rdram_watches(before_rdram, Some(after_rdram), &specs, layout)?;

    let mut entries = Vec::with_capacity(watches.len());
    let mut changed_watch_count = 0usize;

    for (watch, raw) in watches.iter().zip(base.watches) {
        let phys = physical_offset(watch.addr).ok_or(InspectError::OutOfBounds {
            addr: watch.addr,
            len: watch.len,
            rdram_len: before_rdram.len(),
        })?;
        let (before_value, after_value) = match watch.value_type {
            Some(vt) => {
                if watch.len < vt.byte_width() {
                    return Err(InspectError::InvalidArgument(format!(
                        "watch `{}` length {} is smaller than {:?} width {}",
                        watch.label,
                        watch.len,
                        vt,
                        vt.byte_width()
                    )));
                }
                let b = read_scan_value(before_rdram, phys, vt, layout)?;
                let a = read_scan_value(after_rdram, phys, vt, layout)?;
                (b.numeric, a.numeric)
            }
            None => (None, None),
        };
        if raw.changed_bytes > 0 {
            changed_watch_count += 1;
        }
        entries.push(WatchSnapshotDiffEntry {
            label: watch.label.clone(),
            role: watch.role,
            addr_hex: raw.addr_hex,
            len: raw.len,
            value_type: watch.value_type,
            changed_bytes: raw.changed_bytes,
            before_sha256_hex: raw.before_sha256_hex,
            after_sha256_hex: raw.after_sha256_hex.unwrap_or_default(),
            before_hex: raw.before_hex,
            after_hex: raw.after_hex.unwrap_or_default(),
            before_value,
            after_value,
            word_diffs: raw.word_diffs,
        });
    }

    Ok(WatchSnapshotDiffReport {
        schema: WATCH_SNAPSHOT_DIFF_SCHEMA_V1.to_owned(),
        layout,
        before_snapshot_id: before_snapshot_id.to_owned(),
        after_snapshot_id: after_snapshot_id.to_owned(),
        before_frame,
        after_frame,
        changed_watch_count,
        entries,
    })
}

/// Read logical bytes + optional typed value at `addr` for `rdram_read`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RdramReadReport {
    pub snapshot_id: String,
    pub frame: u64,
    pub layout: RdramLayout,
    pub addr_hex: String,
    pub len: usize,
    pub sha256_hex: String,
    pub bytes_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_type: Option<ScanValueType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
}

pub fn read_rdram_region(
    snapshot_id: &str,
    frame: u64,
    rdram: &[u8],
    addr: u32,
    len: usize,
    value_type: Option<ScanValueType>,
    layout: RdramLayout,
) -> Result<RdramReadReport, InspectError> {
    validate_rdram_layout_len(rdram, layout)?;
    if len == 0 || len > 65_536 {
        return Err(InspectError::InvalidArgument(format!(
            "rdram_read len {len} must be in 1..=65536"
        )));
    }
    let phys = physical_offset(addr).ok_or(InspectError::OutOfBounds {
        addr,
        len,
        rdram_len: rdram.len(),
    })?;
    let bytes = read_logical_bytes(rdram, phys, len, layout)?;
    let value = match value_type {
        Some(vt) => {
            if len < vt.byte_width() {
                return Err(InspectError::InvalidArgument(format!(
                    "rdram_read len {len} is smaller than {:?} width {}",
                    vt,
                    vt.byte_width()
                )));
            }
            read_scan_value(rdram, phys, vt, layout)?.numeric
        }
        None => None,
    };

    Ok(RdramReadReport {
        snapshot_id: snapshot_id.to_owned(),
        frame,
        layout,
        addr_hex: hex32(addr),
        len,
        sha256_hex: encode_hex(&Sha256::digest(&bytes)),
        bytes_hex: encode_hex(&bytes),
        value_type,
        value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_predicate_rejects_unknown_fields_in_json() {
        let err = serde_json::from_str::<DiffPredicate>(r#"{"kind":"changed","typo":1}"#);
        assert!(err.is_err(), "unknown field on Changed must be rejected");
        let err = serde_json::from_str::<DiffPredicate>(
            r#"{"kind":"equals","value":10,"extra_key":true}"#,
        );
        assert!(err.is_err(), "unknown field on Equals must be rejected");
    }

    #[test]
    fn bitmask_predicate_rejects_bits_outside_value_type_width() {
        let pred = DiffPredicate::BitmaskChanged { mask: 0x0100 };
        assert!(matches!(
            pred.validate(ScanValueType::U8),
            Err(InspectError::InvalidArgument(_))
        ));
        assert!(pred.validate(ScanValueType::U16).is_ok());

        let wide = DiffPredicate::BitmaskChanged { mask: 0x0001_0000 };
        assert!(matches!(
            wide.validate(ScanValueType::U16),
            Err(InspectError::InvalidArgument(_))
        ));
        assert!(wide.validate(ScanValueType::U32).is_ok());
    }

    #[test]
    fn diff_named_watches_rejects_unaligned_or_short_value_type() {
        let rdram = vec![0u8; 0x100];
        let short_watch = NamedWatch {
            label: "bad_len".to_owned(),
            addr: 0x8000_0004,
            len: 2,
            value_type: Some(ScanValueType::U32),
            role: WatchRole::Custom,
        };
        assert!(matches!(
            diff_named_watches(
                "b",
                0,
                &rdram,
                "a",
                1,
                &rdram,
                &[short_watch],
                RdramLayout::WordNative
            ),
            Err(InspectError::InvalidArgument(_))
        ));

        let unaligned_watch = NamedWatch {
            label: "bad_align".to_owned(),
            addr: 0x8000_0002,
            len: 4,
            value_type: Some(ScanValueType::U32),
            role: WatchRole::Custom,
        };
        assert!(matches!(
            diff_named_watches(
                "b",
                0,
                &rdram,
                "a",
                1,
                &rdram,
                &[unaligned_watch],
                RdramLayout::WordNative
            ),
            Err(InspectError::Unaligned { addr: 2, align: 4 })
        ));
    }
}
