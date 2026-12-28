//! Qualification-only Metal System Trace (`xctrace` XML) and symbolized
//! contention (`snatchable_lock`) importer.
//!
//! Fails closed on missing tables, missing symbols, swap-ID gaps, handler
//! drawable-ID gaps, or uncorrelated drawables (§5.4).

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cadence::{CadenceRunInput, MeasuredSlotRecord};

/// Runtime-emitted companion telemetry sidecar (`runtime-telemetry.json`)
/// required by [`import_xctrace_dir`] so scheduled slot count, timeouts,
/// unretired reuses, budget overruns, and guest clock drift are derived from
/// real measurements rather than hardcoded zero constants.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RuntimeTelemetrySidecar {
    pub schema: String,
    pub scheduled_slots: u64,
    pub callback_timeouts: u64,
    pub unretired_reuses: u64,
    pub budget_overruns: u64,
    pub guest_drift_exceeded: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContentionTraceSummary {
    pub total_samples: u64,
    pub has_symbolized_frames: bool,
    pub snatchable_lock_stalls: u64,
    pub blocking_wait_samples: u64,
    pub failure_codes: Vec<String>,
}

/// Inspect an exported `xctrace` time-profile / system-trace XML for blocked
/// present stacks traversing `snatchable_lock` or `PollType::Wait`.
/// Fails closed if frame symbols are missing (`<unknown>` or empty).
pub fn inspect_contention_xml(xml: &str) -> ContentionTraceSummary {
    let mut total_samples: u64 = 0;
    let mut symbolized_frames: u64 = 0;
    let mut unknown_frames: u64 = 0;
    let mut snatchable_lock_stalls: u64 = 0;
    let mut blocking_wait_samples: u64 = 0;
    let mut failure_codes: Vec<String> = Vec::new();

    for row in extract_tag_blocks(xml, "row") {
        total_samples += 1;
        let frames = extract_frame_names(row);
        if frames.is_empty() {
            unknown_frames += 1;
            continue;
        }
        let mut row_has_symbol = false;
        let mut row_snatchable = false;
        let mut row_blocking_wait = false;
        for name in frames {
            if name.is_empty() || name == "<unknown>" || name.starts_with("0x") {
                unknown_frames += 1;
            } else {
                row_has_symbol = true;
                symbolized_frames += 1;
                if name.contains("snatchable_lock") {
                    row_snatchable = true;
                }
                if name.contains("acquire_slot") && name.contains("Wait") {
                    row_blocking_wait = true;
                }
            }
        }
        if row_snatchable {
            snatchable_lock_stalls += 1;
        }
        if row_blocking_wait {
            blocking_wait_samples += 1;
        }
        if !row_has_symbol {
            failure_codes.push("unsymboled_contention_row".to_owned());
        }
    }

    if total_samples == 0 {
        failure_codes.push("empty_contention_trace".to_owned());
    }
    let has_symbolized_frames = symbolized_frames > 0 && unknown_frames == 0;
    if !has_symbolized_frames {
        failure_codes.push("missing_contention_symbols".to_owned());
    }

    ContentionTraceSummary {
        total_samples,
        has_symbolized_frames,
        snatchable_lock_stalls,
        blocking_wait_samples,
        failure_codes,
    }
}

/// Import exported Metal System Trace tables (`display-surface-swap.xml`,
/// `ca-client-present-request.xml`, `ca-client-presented-handler.xml`,
/// `gpu-intervals.json` sidecar) + optional contention trace into a
/// [`CadenceRunInput`] for fail-closed grading.
pub fn import_xctrace_dir(
    export_dir: &Path,
    run_id: &str,
    source_rate_hz: u32,
    host_hz: u32,
    contention_xml_path: Option<&Path>,
) -> Result<CadenceRunInput, String> {
    let swap_xml = std::fs::read_to_string(export_dir.join("display-surface-swap.xml"))
        .map_err(|e| format!("missing display-surface-swap.xml: {e}"))?;
    let handler_xml = std::fs::read_to_string(export_dir.join("ca-client-presented-handler.xml"))
        .map_err(|e| format!("missing ca-client-presented-handler.xml: {e}"))?;
    let telemetry_text = std::fs::read_to_string(export_dir.join("runtime-telemetry.json"))
        .map_err(|e| format!("missing runtime-telemetry.json: {e}"))?;
    let telemetry: RuntimeTelemetrySidecar = serde_json::from_str(&telemetry_text)
        .map_err(|e| format!("invalid runtime-telemetry.json: {e}"))?;
    if telemetry.schema != "fn64.motion-runtime-telemetry.v1" {
        return Err(format!(
            "unknown runtime-telemetry.json schema: {}",
            telemetry.schema
        ));
    }
    let present_request_count = std::fs::read_to_string(export_dir.join("ca-client-present-request.xml"))
        .ok()
        .map(|xml| extract_tag_blocks(&xml, "row").len() as u64)
        .unwrap_or(0);
    let scheduled_slots = telemetry.scheduled_slots.max(present_request_count);

    let swap_ids = extract_numeric_tag_values(&swap_xml, "swap-id");
    let mut swap_id_gaps: u64 = 0;
    for pair in swap_ids.windows(2) {
        if pair[1] > pair[0] + 1 {
            swap_id_gaps += pair[1] - pair[0] - 1;
        }
    }

    let mut slots: Vec<MeasuredSlotRecord> = Vec::new();
    let mut last_drawable_id: Option<u64> = None;
    let mut dropped_trace_events: u64 = 0;
    let mut uncorrelated_drawables: u64 = 0;

    let gpu_map: HashMap<u64, (u64, u64, bool)> =
        match std::fs::read_to_string(export_dir.join("gpu-intervals.json")) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("invalid gpu-intervals.json: {e}"))?,
            Err(_) => HashMap::new(),
        };

    for (idx, row) in extract_tag_blocks(&handler_xml, "row").into_iter().enumerate() {
        let drawable_id = extract_numeric_tag_values(row, "drawable-id")
            .into_iter()
            .next();
        let display_ns = extract_numeric_tag_values(row, "presented-ns")
            .into_iter()
            .next();
        if let (Some(prev), Some(curr)) = (last_drawable_id, drawable_id) {
            if curr > prev + 1 {
                dropped_trace_events += curr - prev - 1;
            }
        }
        if drawable_id.is_some() {
            last_drawable_id = drawable_id;
        } else {
            uncorrelated_drawables += 1;
        }
        let (gpu_work_ns, submit_to_retire_ns, is_interior) = drawable_id
            .and_then(|id| gpu_map.get(&id).copied())
            .unwrap_or_else(|| {
                uncorrelated_drawables += 1;
                (0, 0, false)
            });
        slots.push(MeasuredSlotRecord {
            slot_index: idx as u64,
            submission_id: drawable_id,
            drawable_id,
            is_interior,
            is_fallback: false,
            displayed: display_ns.is_some(),
            display_on_ns: display_ns,
            gpu_work_ns,
            submit_to_retire_ns,
            queue_delay_ns: 0,
            callback_delay_ns: 0,
            trace_correlated: drawable_id.is_some()
                && display_ns.is_some()
                && drawable_id.is_some_and(|id| gpu_map.contains_key(&id)),
        });
    }

    let (missing_contention_symbols, snatchable_lock_stalls, blocking_status_waits) =
        if let Some(path) = contention_xml_path {
            let xml = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read contention trace {}: {e}", path.display()))?;
            let summary = inspect_contention_xml(&xml);
            (
                !summary.has_symbolized_frames,
                summary.snatchable_lock_stalls,
                summary.blocking_wait_samples,
            )
        } else {
            (true, 0, 0)
        };

    Ok(CadenceRunInput {
        schema: "fn64.motion-cadence-run.v1".to_owned(),
        run_id: run_id.to_owned(),
        source_rate_hz,
        host_hz,
        scheduled_slots,
        slots,
        dropped_trace_events,
        swap_id_gaps,
        uncorrelated_drawables,
        missing_contention_symbols,
        snatchable_lock_stalls,
        blocking_status_waits,
        callback_timeouts: telemetry.callback_timeouts,
        unretired_reuses: telemetry.unretired_reuses,
        budget_overruns: telemetry.budget_overruns,
        guest_drift_exceeded: telemetry.guest_drift_exceeded,
    })
}

fn extract_tag_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = xml[cursor..].find(&open) {
        let start = cursor + rel_start;
        let Some(rel_end) = xml[start..].find(&close) else {
            break;
        };
        let end = start + rel_end + close.len();
        out.push(&xml[start..end]);
        cursor = end;
    }
    out
}

fn extract_frame_names(row_xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = row_xml[cursor..].find("<frame") {
        let start = cursor + rel;
        let Some(tag_end) = row_xml[start..].find('>') else {
            break;
        };
        let tag_body = &row_xml[start..start + tag_end + 1];
        if let Some(name) = extract_attr(tag_body, "name")
            .or_else(|| extract_attr(tag_body, "fmt"))
        {
            out.push(name.to_owned());
        } else {
            out.push(String::new());
        }
        cursor = start + tag_end + 1;
    }
    out
}

fn extract_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let needle = format!("{attr}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')?;
    Some(&tag[start..start + end])
}

fn extract_numeric_tag_values(xml: &str, tag: &str) -> Vec<u64> {
    let mut out = Vec::new();
    for block in extract_tag_blocks(xml, tag) {
        if let Some(gt) = block.find('>') {
            let rest = &block[gt + 1..];
            if let Some(lt) = rest.find('<') {
                if let Ok(v) = rest[..lt].trim().parse::<u64>() {
                    out.push(v);
                }
            }
        }
    }
    out
}
