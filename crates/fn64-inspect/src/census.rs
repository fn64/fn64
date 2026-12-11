//! Deterministic symbol and function call census over guest execution traces.
//!
//! Aggregates observed guest call events (`callee_vram`, `caller_vram`,
//! `frame`, optional registers and cycle counts) with optional symbol metadata
//! to surface per-frame hooks, projection builders, one-shot initializers, and
//! differential gameplay-vs-menu function activity.

use crate::{hex32, parse_u32_hex_or_dec, InspectError, FOUR_THREE_BITS};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const CALL_CENSUS_SCHEMA_V1: &str = "fn64.inspect.call-census.v1";
pub const CALL_CENSUS_DIFF_SCHEMA_V1: &str = "fn64.inspect.call-census-diff.v1";

const MAX_SAMPLE_ARG0: usize = 8;
const MAX_TOP_CALLERS: usize = 8;

/// Deserialize a `u32` from either a JSON integer or a hex/decimal string.
pub fn de_u32_hex_or_int<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Num(u32),
        Str(String),
    }
    match Repr::deserialize(deserializer)? {
        Repr::Num(v) => Ok(v),
        Repr::Str(s) => parse_u32_hex_or_dec(&s).map_err(serde::de::Error::custom),
    }
}

/// Deserialize an `Option<u32>` from null, a JSON integer, or a hex/decimal string.
pub fn de_opt_u32_hex_or_int<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Num(u32),
        Str(String),
    }
    match Option::<Repr>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Repr::Num(v)) => Ok(Some(v)),
        Some(Repr::Str(s)) => parse_u32_hex_or_dec(&s)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

/// Caller-supplied symbol table entry (zero game symbols are hardcoded in
/// `fn64-inspect`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolEntry {
    #[serde(deserialize_with = "de_u32_hex_or_int")]
    pub vram: u32,
    #[serde(default, deserialize_with = "de_opt_u32_hex_or_int")]
    pub size: Option<u32>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
}

/// One observed guest function invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallEventRecord {
    #[serde(deserialize_with = "de_u32_hex_or_int")]
    pub callee_vram: u32,
    #[serde(deserialize_with = "de_u32_hex_or_int")]
    pub caller_vram: u32,
    #[serde(default)]
    pub frame: u64,
    #[serde(default, deserialize_with = "de_opt_u32_hex_or_int")]
    pub arg0: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_u32_hex_or_int")]
    pub arg1: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_u32_hex_or_int")]
    pub arg2: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_u32_hex_or_int")]
    pub arg3: Option<u32>,
    #[serde(default)]
    pub duration_cycles: Option<u64>,
}

/// Deterministic symbol resolver supporting exact entry lookup and interior
/// return-address offset formatting (`sym+0xNN`).
#[derive(Debug, Clone, Default)]
pub struct SymbolResolver {
    by_start: BTreeMap<u32, SymbolEntry>,
}

impl SymbolResolver {
    pub fn new(entries: &[SymbolEntry]) -> Self {
        let mut by_start = BTreeMap::new();
        for entry in entries {
            by_start.insert(entry.vram, entry.clone());
        }
        Self { by_start }
    }

    pub fn resolve_exact(&self, vram: u32) -> Option<&SymbolEntry> {
        self.by_start.get(&vram)
    }

    pub fn resolve_label(&self, vram: u32) -> Option<String> {
        if let Some(exact) = self.by_start.get(&vram) {
            return Some(exact.name.clone());
        }
        let (&start, sym) = self.by_start.range(..=vram).next_back()?;
        let size = sym.size?;
        let end = start.checked_add(size)?;
        if vram < end {
            let offset = vram - start;
            Some(format!("{}+0x{:x}", sym.name, offset))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct CallCensusOptions {
    pub from_frame: Option<u64>,
    pub to_frame: Option<u64>,
    pub min_calls: usize,
    pub top: Option<usize>,
    pub symbol_filter: Option<String>,
}

impl Default for CallCensusOptions {
    fn default() -> Self {
        Self {
            from_frame: None,
            to_frame: None,
            min_calls: 1,
            top: None,
            symbol_filter: None,
        }
    }
}

impl CallCensusOptions {
    pub fn validate(&self) -> Result<(), InspectError> {
        if self.min_calls == 0 {
            return Err(InspectError::InvalidArgument(
                "call_census min_calls must be >= 1".to_owned(),
            ));
        }
        if self.top == Some(0) {
            return Err(InspectError::InvalidArgument(
                "call_census top must be >= 1".to_owned(),
            ));
        }
        if let (Some(lo), Some(hi)) = (self.from_frame, self.to_frame) {
            if lo > hi {
                return Err(InspectError::InvalidArgument(format!(
                    "call_census from_frame ({lo}) exceeds to_frame ({hi})"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerCountEntry {
    pub caller_vram_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub call_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCensusEntry {
    pub callee_vram_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    pub call_count: usize,
    pub distinct_frames: usize,
    pub calls_per_frame_avg: f64,
    pub first_frame: u64,
    pub last_frame: u64,
    pub distinct_callers: usize,
    pub top_callers: Vec<CallerCountEntry>,
    pub distinct_arg0_count: usize,
    pub sample_arg0_hex: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cycles: Option<u64>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallCensusReport {
    pub schema: String,
    pub total_events: usize,
    /// Distinct callees observed in the selected frame window before
    /// `min_calls` / `symbol_filter` / `top` filtering.
    pub unique_callees: usize,
    /// Distinct callees matching `min_calls` and `symbol_filter` before `top`
    /// truncation.
    pub matched_callees: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub unique_callers: usize,
    pub frames_observed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_range: Option<[u64; 2]>,
    pub functions: Vec<FunctionCensusEntry>,
}

#[derive(Default)]
struct CalleeAcc {
    call_count: usize,
    frames: BTreeSet<u64>,
    callers: BTreeMap<u32, usize>,
    arg0s: BTreeSet<u32>,
    saw_four_three_arg3: bool,
    total_cycles: Option<u64>,
}

pub fn compute_call_census(
    events: &[CallEventRecord],
    symbols: &[SymbolEntry],
    opts: &CallCensusOptions,
) -> CallCensusReport {
    let resolver = SymbolResolver::new(symbols);
    let mut per_callee: BTreeMap<u32, CalleeAcc> = BTreeMap::new();
    let mut all_callers: BTreeSet<u32> = BTreeSet::new();
    let mut all_frames: BTreeSet<u64> = BTreeSet::new();
    let mut total_events = 0usize;

    for ev in events {
        if let Some(min_f) = opts.from_frame {
            if ev.frame < min_f {
                continue;
            }
        }
        if let Some(max_f) = opts.to_frame {
            if ev.frame > max_f {
                continue;
            }
        }
        total_events += 1;
        all_callers.insert(ev.caller_vram);
        all_frames.insert(ev.frame);

        let acc = per_callee.entry(ev.callee_vram).or_default();
        acc.call_count += 1;
        acc.frames.insert(ev.frame);
        *acc.callers.entry(ev.caller_vram).or_insert(0) += 1;
        if let Some(a0) = ev.arg0 {
            acc.arg0s.insert(a0);
        }
        if ev.arg3 == Some(FOUR_THREE_BITS) {
            acc.saw_four_three_arg3 = true;
        }
        if let Some(c) = ev.duration_cycles {
            acc.total_cycles = Some(acc.total_cycles.unwrap_or(0).saturating_add(c));
        }
    }

    let frames_observed = all_frames.len();
    let frame_range = all_frames
        .first()
        .zip(all_frames.last())
        .map(|(&first, &last)| [first, last]);
    let total_unique_callees = per_callee.len();
    let filter_lower = opts.symbol_filter.as_deref().map(str::to_ascii_lowercase);
    let min_calls = opts.min_calls.max(1);

    let mut functions = Vec::with_capacity(per_callee.len());
    for (callee, acc) in per_callee {
        if acc.call_count < min_calls {
            continue;
        }
        let exact = resolver.resolve_exact(callee);
        let symbol = exact
            .map(|s| s.name.clone())
            .or_else(|| resolver.resolve_label(callee));
        let section = exact.and_then(|s| s.section.clone());
        let callee_hex = hex32(callee);

        if let Some(needle) = &filter_lower {
            let matches_sym = symbol
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase().contains(needle));
            let matches_hex = callee_hex.contains(needle);
            if !matches_sym && !matches_hex {
                continue;
            }
        }

        let distinct_frames = acc.frames.len();
        let first_frame = acc.frames.first().copied().unwrap_or(0);
        let last_frame = acc.frames.last().copied().unwrap_or(0);
        let calls_per_frame_avg = if frames_observed > 0 {
            (acc.call_count as f64) / (frames_observed as f64)
        } else {
            0.0
        };

        let mut top_callers: Vec<CallerCountEntry> = acc
            .callers
            .iter()
            .map(|(&caller_vram, &call_count)| CallerCountEntry {
                caller_vram_hex: hex32(caller_vram),
                symbol: resolver.resolve_label(caller_vram),
                call_count,
            })
            .collect();
        top_callers.sort_by(|a, b| {
            b.call_count
                .cmp(&a.call_count)
                .then_with(|| a.caller_vram_hex.cmp(&b.caller_vram_hex))
        });
        top_callers.truncate(MAX_TOP_CALLERS);

        let mut tags = Vec::new();
        if frames_observed >= 2 && distinct_frames * 5 >= frames_observed * 4 {
            tags.push("per-frame".to_owned());
        }
        if calls_per_frame_avg >= 10.0 {
            tags.push("hot".to_owned());
        }
        if acc.call_count == 1 {
            tags.push("one-shot".to_owned());
        }
        if acc.saw_four_three_arg3 {
            tags.push("projection-candidate".to_owned());
        }

        functions.push(FunctionCensusEntry {
            callee_vram_hex: callee_hex,
            symbol,
            section,
            call_count: acc.call_count,
            distinct_frames,
            calls_per_frame_avg,
            first_frame,
            last_frame,
            distinct_callers: acc.callers.len(),
            top_callers,
            distinct_arg0_count: acc.arg0s.len(),
            sample_arg0_hex: acc
                .arg0s
                .iter()
                .take(MAX_SAMPLE_ARG0)
                .copied()
                .map(hex32)
                .collect(),
            total_cycles: acc.total_cycles,
            tags,
        });
    }

    functions.sort_by(|a, b| {
        b.call_count
            .cmp(&a.call_count)
            .then_with(|| a.callee_vram_hex.cmp(&b.callee_vram_hex))
    });
    let matched_callees = functions.len();
    let truncated = opts.top.is_some_and(|limit| matched_callees > limit);
    if let Some(top) = opts.top {
        functions.truncate(top);
    }

    CallCensusReport {
        schema: CALL_CENSUS_SCHEMA_V1.to_owned(),
        total_events,
        unique_callees: total_unique_callees,
        matched_callees,
        truncated,
        unique_callers: all_callers.len(),
        frames_observed,
        frame_range,
        functions,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCensusDelta {
    pub callee_vram_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub before_calls: usize,
    pub after_calls: usize,
    pub delta_calls: i64,
    pub before_calls_per_frame: f64,
    pub after_calls_per_frame: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallCensusDiffReport {
    pub schema: String,
    pub before_total_events: usize,
    pub after_total_events: usize,
    pub before_frames_observed: usize,
    pub after_frames_observed: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub added_functions: Vec<FunctionCensusEntry>,
    pub removed_functions: Vec<FunctionCensusEntry>,
    pub changed_functions: Vec<FunctionCensusDelta>,
}

pub fn diff_call_census(
    before_events: &[CallEventRecord],
    after_events: &[CallEventRecord],
    symbols: &[SymbolEntry],
    top: Option<usize>,
) -> CallCensusDiffReport {
    let base_opts = CallCensusOptions::default();
    let before = compute_call_census(before_events, symbols, &base_opts);
    let after = compute_call_census(after_events, symbols, &base_opts);

    let before_map: BTreeMap<String, FunctionCensusEntry> = before
        .functions
        .into_iter()
        .map(|f| (f.callee_vram_hex.clone(), f))
        .collect();
    let after_map: BTreeMap<String, FunctionCensusEntry> = after
        .functions
        .into_iter()
        .map(|f| (f.callee_vram_hex.clone(), f))
        .collect();

    let mut added_functions = Vec::new();
    let mut removed_functions = Vec::new();
    let mut changed_functions = Vec::new();

    for (addr, after_entry) in &after_map {
        match before_map.get(addr) {
            None => added_functions.push(after_entry.clone()),
            Some(before_entry) => {
                if before_entry.call_count != after_entry.call_count
                    || (before_entry.calls_per_frame_avg - after_entry.calls_per_frame_avg).abs()
                        > 1e-6
                {
                    changed_functions.push(FunctionCensusDelta {
                        callee_vram_hex: addr.clone(),
                        symbol: after_entry
                            .symbol
                            .clone()
                            .or_else(|| before_entry.symbol.clone()),
                        before_calls: before_entry.call_count,
                        after_calls: after_entry.call_count,
                        delta_calls: (after_entry.call_count as i64)
                            - (before_entry.call_count as i64),
                        before_calls_per_frame: before_entry.calls_per_frame_avg,
                        after_calls_per_frame: after_entry.calls_per_frame_avg,
                    });
                }
            }
        }
    }

    for (addr, before_entry) in &before_map {
        if !after_map.contains_key(addr) {
            removed_functions.push(before_entry.clone());
        }
    }

    added_functions.sort_by(|a, b| {
        b.call_count
            .cmp(&a.call_count)
            .then_with(|| a.callee_vram_hex.cmp(&b.callee_vram_hex))
    });
    removed_functions.sort_by(|a, b| {
        b.call_count
            .cmp(&a.call_count)
            .then_with(|| a.callee_vram_hex.cmp(&b.callee_vram_hex))
    });
    changed_functions.sort_by(|a, b| {
        b.delta_calls
            .unsigned_abs()
            .cmp(&a.delta_calls.unsigned_abs())
            .then_with(|| a.callee_vram_hex.cmp(&b.callee_vram_hex))
    });

    let truncated = top.is_some_and(|limit| {
        added_functions.len() > limit
            || removed_functions.len() > limit
            || changed_functions.len() > limit
    });
    if let Some(limit) = top {
        added_functions.truncate(limit);
        removed_functions.truncate(limit);
        changed_functions.truncate(limit);
    }

    CallCensusDiffReport {
        schema: CALL_CENSUS_DIFF_SCHEMA_V1.to_owned(),
        before_total_events: before.total_events,
        after_total_events: after.total_events,
        before_frames_observed: before.frames_observed,
        after_frames_observed: after.frames_observed,
        truncated,
        added_functions,
        removed_functions,
        changed_functions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn census_options_validate_rejects_zero_and_inverted_ranges() {
        let mut opts = CallCensusOptions::default();
        assert!(opts.validate().is_ok());

        opts.min_calls = 0;
        assert!(opts.validate().is_err());

        opts.min_calls = 1;
        opts.top = Some(0);
        assert!(opts.validate().is_err());

        opts.top = Some(5);
        opts.from_frame = Some(10);
        opts.to_frame = Some(5);
        assert!(opts.validate().is_err());
    }

    #[test]
    fn census_distinguishes_total_unique_callees_from_filtered_and_truncated() {
        let syms = vec![
            SymbolEntry {
                vram: 0x8001_0000,
                size: Some(0x40),
                name: "alpha_fn".to_owned(),
                section: None,
            },
            SymbolEntry {
                vram: 0x8001_0100,
                size: Some(0x40),
                name: "beta_fn".to_owned(),
                section: None,
            },
            SymbolEntry {
                vram: 0x8001_0200,
                size: Some(0x40),
                name: "gamma_fn".to_owned(),
                section: None,
            },
        ];
        let events = vec![
            CallEventRecord {
                callee_vram: 0x8001_0000,
                caller_vram: 0x8001_0010,
                frame: 1,
                arg0: None,
                arg1: None,
                arg2: None,
                arg3: None,
                duration_cycles: None,
            },
            CallEventRecord {
                callee_vram: 0x8001_0000,
                caller_vram: 0x8001_0010,
                frame: 2,
                arg0: None,
                arg1: None,
                arg2: None,
                arg3: None,
                duration_cycles: None,
            },
            CallEventRecord {
                callee_vram: 0x8001_0100,
                caller_vram: 0x8001_0010,
                frame: 1,
                arg0: None,
                arg1: None,
                arg2: None,
                arg3: None,
                duration_cycles: None,
            },
            CallEventRecord {
                callee_vram: 0x8001_0100,
                caller_vram: 0x8001_0010,
                frame: 2,
                arg0: None,
                arg1: None,
                arg2: None,
                arg3: None,
                duration_cycles: None,
            },
            CallEventRecord {
                callee_vram: 0x8001_0200,
                caller_vram: 0x8001_0010,
                frame: 1,
                arg0: None,
                arg1: None,
                arg2: None,
                arg3: None,
                duration_cycles: None,
            },
        ];
        let report = compute_call_census(
            &events,
            &syms,
            &CallCensusOptions {
                min_calls: 2,
                top: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(report.unique_callees, 3);
        assert_eq!(report.matched_callees, 2);
        assert!(report.truncated);
        assert_eq!(report.functions.len(), 1);
    }
}
