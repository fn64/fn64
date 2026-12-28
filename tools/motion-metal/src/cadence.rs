//! Nearest-rank 120 Hz visible cadence, GPU/retirement budget, and contention
//! grader enforcing Slice 1F (§5.4) acceptance thresholds fail-closed.

use serde::{Deserialize, Serialize};

/// Frozen Slice 1F acceptance thresholds (§5.4). Any alteration changes the
/// policy digest and fails `qualify-motion.py verify`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CadenceThresholdPolicy {
    pub schema: String,
    pub slice: u32,
    pub required_host_hz: u32,
    pub min_scheduled_slots: u64,
    pub min_duration_ns: u64,
    pub p50_max_ms_2dp: f64,
    pub p95_max_ms_unrounded: f64,
    pub p99_max_ms: f64,
    pub max_interval_forbidden_ms: f64,
    pub min_displayed_slot_ratio: f64,
    pub max_gpu_work_ms: f64,
    pub max_submit_to_retire_ms: f64,
    pub max_snatchable_lock_stalls: u64,
    pub max_blocking_status_waits: u64,
    pub max_timeouts: u64,
    pub max_unretired_reuses: u64,
    pub max_budget_overruns: u64,
}

impl Default for CadenceThresholdPolicy {
    fn default() -> Self {
        Self::slice_1()
    }
}

impl CadenceThresholdPolicy {
    pub fn slice_1() -> Self {
        Self {
            schema: "fn64.motion-cadence-policy.v1".to_owned(),
            slice: 1,
            required_host_hz: 120,
            min_scheduled_slots: 120,
            min_duration_ns: 900_000_000,
            p50_max_ms_2dp: 8.33,
            p95_max_ms_unrounded: 10.00,
            p99_max_ms: 12.00,
            max_interval_forbidden_ms: 16.67,
            min_displayed_slot_ratio: 0.999,
            max_gpu_work_ms: 8.30,
            max_submit_to_retire_ms: 8.30,
            max_snatchable_lock_stalls: 0,
            max_blocking_status_waits: 0,
            max_timeouts: 0,
            max_unretired_reuses: 0,
            max_budget_overruns: 0,
        }
    }
}

/// One measured display/GPU slot record exported by the live runner or
/// correlated from an `xctrace` Metal System Trace.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeasuredSlotRecord {
    pub slot_index: u64,
    pub submission_id: Option<u64>,
    pub drawable_id: Option<u64>,
    pub is_interior: bool,
    pub is_fallback: bool,
    pub displayed: bool,
    /// Monotonic displayed drawable timestamp in nanoseconds (`None` if missed/not displayed).
    pub display_on_ns: Option<u64>,
    /// Aggregate GPU pass execution time in nanoseconds for this slot.
    pub gpu_work_ns: u64,
    /// First associated GPU submit to observed retirement callback in nanoseconds.
    pub submit_to_retire_ns: u64,
    pub queue_delay_ns: u64,
    pub callback_delay_ns: u64,
    /// True if this slot's trace rows were intact and correlated to a submission ID.
    pub trace_correlated: bool,
}

/// Complete run trace handed to [`grade_cadence_run`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CadenceRunInput {
    pub schema: String,
    pub run_id: String,
    pub source_rate_hz: u32,
    pub host_hz: u32,
    pub scheduled_slots: u64,
    pub slots: Vec<MeasuredSlotRecord>,
    pub dropped_trace_events: u64,
    pub swap_id_gaps: u64,
    pub uncorrelated_drawables: u64,
    pub missing_contention_symbols: bool,
    pub snatchable_lock_stalls: u64,
    pub blocking_status_waits: u64,
    pub callback_timeouts: u64,
    pub unretired_reuses: u64,
    pub budget_overruns: u64,
    pub guest_drift_exceeded: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CadenceMetricsReport {
    pub schema: String,
    pub run_id: String,
    pub source_rate_hz: u32,
    pub host_hz: u32,
    pub passed: bool,
    pub failure_codes: Vec<String>,
    pub scheduled_slots: u64,
    pub displayed_slots: u64,
    pub missed_slots: u64,
    pub displayed_slot_ratio: f64,
    pub interior_slots: u64,
    pub fallback_slots: u64,
    pub interval_count: usize,
    pub p50_ms: f64,
    pub p50_ms_2dp: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_interval_ms: f64,
    pub intervals_ge_16_67_ms: usize,
    pub duplicate_timestamps: usize,
    pub nonmonotonic_timestamps: usize,
    pub failed_interval_indices: Vec<usize>,
    pub raw_intervals_ns: Vec<u64>,
    pub max_gpu_work_ms: f64,
    pub max_submit_to_retire_ms: f64,
    pub gpu_budget_violations: Vec<u64>,
    pub retire_budget_violations: Vec<u64>,
    pub snatchable_lock_stalls: u64,
    pub dropped_trace_events: u64,
    pub swap_id_gaps: u64,
    pub uncorrelated_drawables: u64,
}

pub fn nearest_rank_ns(sorted: &[u64], percentile: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (percentile * sorted.len()).div_ceil(100);
    sorted[rank.saturating_sub(1)]
}

pub fn grade_cadence_run(
    input: &CadenceRunInput,
    policy: &CadenceThresholdPolicy,
) -> CadenceMetricsReport {
    let mut failures: Vec<String> = Vec::new();
    if input.schema != "fn64.motion-cadence-run.v1" {
        failures.push(format!("unknown_schema:{}", input.schema));
    }
    if input.run_id.trim().is_empty() {
        failures.push("empty_run_id".to_owned());
    }
    if input.host_hz != policy.required_host_hz {
        failures.push(format!(
            "invalid_host_hz:got={},required={}",
            input.host_hz, policy.required_host_hz
        ));
    }
    if !matches!(input.source_rate_hz, 20 | 30 | 60 | 25 | 50) {
        failures.push(format!("invalid_source_rate_hz:{}", input.source_rate_hz));
    }
    if input.scheduled_slots == 0 || input.slots.is_empty() {
        failures.push("empty_slot_trace".to_owned());
    } else if input.scheduled_slots < policy.min_scheduled_slots {
        failures.push(format!(
            "insufficient_scheduled_slots:{}<{}",
            input.scheduled_slots, policy.min_scheduled_slots
        ));
    }
    if input.dropped_trace_events > 0 {
        failures.push(format!("dropped_trace_events:{}", input.dropped_trace_events));
    }
    if input.swap_id_gaps > 0 {
        failures.push(format!("swap_id_gaps:{}", input.swap_id_gaps));
    }
    if input.uncorrelated_drawables > 0 {
        failures.push(format!(
            "uncorrelated_drawables:{}",
            input.uncorrelated_drawables
        ));
    }
    if input.missing_contention_symbols {
        failures.push("missing_contention_symbols".to_owned());
    }
    if input.snatchable_lock_stalls > policy.max_snatchable_lock_stalls {
        failures.push(format!(
            "snatchable_lock_stalls:{}",
            input.snatchable_lock_stalls
        ));
    }
    if input.blocking_status_waits > policy.max_blocking_status_waits {
        failures.push(format!(
            "blocking_status_waits:{}",
            input.blocking_status_waits
        ));
    }
    if input.callback_timeouts > policy.max_timeouts {
        failures.push(format!("callback_timeouts:{}", input.callback_timeouts));
    }
    if input.unretired_reuses > policy.max_unretired_reuses {
        failures.push(format!("unretired_reuses:{}", input.unretired_reuses));
    }
    if input.budget_overruns > policy.max_budget_overruns {
        failures.push(format!("budget_overruns:{}", input.budget_overruns));
    }
    if input.guest_drift_exceeded {
        failures.push("guest_clock_drift_exceeded".to_owned());
    }

    let mut displayed_slots: u64 = 0;
    let mut interior_slots: u64 = 0;
    let mut fallback_slots: u64 = 0;
    let mut display_timestamps: Vec<u64> = Vec::with_capacity(input.slots.len());
    let mut max_gpu_ns: u64 = 0;
    let mut max_retire_ns: u64 = 0;
    let mut gpu_violations: Vec<u64> = Vec::new();
    let mut retire_violations: Vec<u64> = Vec::new();
    let mut uncorrelated_slot_count: u64 = 0;

    let max_gpu_limit_ns = (policy.max_gpu_work_ms * 1_000_000.0).round() as u64;
    let max_retire_limit_ns = (policy.max_submit_to_retire_ms * 1_000_000.0).round() as u64;

    for slot in &input.slots {
        if slot.is_fallback {
            fallback_slots += 1;
        }
        if slot.is_interior && slot.displayed && !slot.is_fallback {
            interior_slots += 1;
        }
        if !slot.trace_correlated {
            uncorrelated_slot_count += 1;
        }
        if slot.displayed {
            displayed_slots += 1;
            if let Some(ts) = slot.display_on_ns {
                display_timestamps.push(ts);
            } else {
                uncorrelated_slot_count += 1;
            }
        }
        if slot.gpu_work_ns > max_gpu_ns {
            max_gpu_ns = slot.gpu_work_ns;
        }
        if slot.submit_to_retire_ns > max_retire_ns {
            max_retire_ns = slot.submit_to_retire_ns;
        }
        if slot.gpu_work_ns >= max_gpu_limit_ns {
            gpu_violations.push(slot.slot_index);
        }
        if slot.submit_to_retire_ns >= max_retire_limit_ns {
            retire_violations.push(slot.slot_index);
        }
    }

    if uncorrelated_slot_count > 0 {
        failures.push(format!("uncorrelated_slot_rows:{uncorrelated_slot_count}"));
    }
    if interior_slots == 0 && input.host_hz > input.source_rate_hz {
        failures.push("zero_interior_motion_slots".to_owned());
    }
    if fallback_slots == input.slots.len() as u64 && !input.slots.is_empty() {
        failures.push("all_slots_ordinary_fallback".to_owned());
    }

    let missed_slots = input.scheduled_slots.saturating_sub(displayed_slots);
    let displayed_slot_ratio = if input.scheduled_slots > 0 {
        displayed_slots as f64 / input.scheduled_slots as f64
    } else {
        0.0
    };
    if displayed_slot_ratio < policy.min_displayed_slot_ratio {
        failures.push(format!(
            "displayed_slot_ratio_below_min:{displayed_slot_ratio:.6}<{:.6}",
            policy.min_displayed_slot_ratio
        ));
    }

    let mut raw_intervals_ns: Vec<u64> = Vec::with_capacity(display_timestamps.len());
    let mut duplicate_timestamps: usize = 0;
    let mut nonmonotonic_timestamps: usize = 0;
    let mut failed_interval_indices: Vec<usize> = Vec::new();
    let forbidden_ns = (policy.max_interval_forbidden_ms * 1_000_000.0).round() as u64;

    for (idx, pair) in display_timestamps.windows(2).enumerate() {
        let (a, b) = (pair[0], pair[1]);
        if b == a {
            duplicate_timestamps += 1;
            failed_interval_indices.push(idx);
            raw_intervals_ns.push(0);
        } else if b < a {
            nonmonotonic_timestamps += 1;
            failed_interval_indices.push(idx);
            raw_intervals_ns.push(0);
        } else {
            let dt = b - a;
            if dt >= forbidden_ns {
                failed_interval_indices.push(idx);
            }
            raw_intervals_ns.push(dt);
        }
    }

    if duplicate_timestamps > 0 {
        failures.push(format!("duplicate_display_timestamps:{duplicate_timestamps}"));
    }
    if nonmonotonic_timestamps > 0 {
        failures.push(format!(
            "nonmonotonic_display_timestamps:{nonmonotonic_timestamps}"
        ));
    }
    if raw_intervals_ns.is_empty() {
        failures.push("insufficient_display_intervals".to_owned());
    } else if let (Some(&first), Some(&last)) = (display_timestamps.first(), display_timestamps.last()) {
        let span_ns = last.saturating_sub(first);
        if span_ns < policy.min_duration_ns {
            failures.push(format!(
                "insufficient_trace_duration_ns:{span_ns}<{}",
                policy.min_duration_ns
            ));
        }
    }

    let mut sorted = raw_intervals_ns.clone();
    sorted.sort_unstable();
    let p50_ms = nearest_rank_ns(&sorted, 50) as f64 / 1_000_000.0;
    let p50_ms_2dp = (p50_ms * 100.0).round() / 100.0;
    let p95_ms = nearest_rank_ns(&sorted, 95) as f64 / 1_000_000.0;
    let p99_ms = nearest_rank_ns(&sorted, 99) as f64 / 1_000_000.0;
    let max_interval_ms = sorted.last().copied().unwrap_or(0) as f64 / 1_000_000.0;
    let intervals_ge_16_67_ms = raw_intervals_ns
        .iter()
        .filter(|&&dt| dt >= forbidden_ns)
        .count();

    if p50_ms_2dp > policy.p50_max_ms_2dp {
        failures.push(format!(
            "p50_exceeded:{p50_ms_2dp:.2}>{:.2}",
            policy.p50_max_ms_2dp
        ));
    }
    if p95_ms >= policy.p95_max_ms_unrounded {
        failures.push(format!(
            "p95_exceeded:{p95_ms:.4}>={:.2}",
            policy.p95_max_ms_unrounded
        ));
    }
    if p99_ms >= policy.p99_max_ms {
        failures.push(format!("p99_exceeded:{p99_ms:.4}>={:.2}", policy.p99_max_ms));
    }
    if intervals_ge_16_67_ms > 0 {
        failures.push(format!("intervals_ge_16_67_ms:{intervals_ge_16_67_ms}"));
    }
    if !gpu_violations.is_empty() {
        failures.push(format!(
            "gpu_work_budget_exceeded:count={},max_ms={:.3}",
            gpu_violations.len(),
            max_gpu_ns as f64 / 1_000_000.0
        ));
    }
    if !retire_violations.is_empty() {
        failures.push(format!(
            "submit_to_retire_budget_exceeded:count={},max_ms={:.3}",
            retire_violations.len(),
            max_retire_ns as f64 / 1_000_000.0
        ));
    }

    CadenceMetricsReport {
        schema: "fn64.motion-cadence-metrics.v1".to_owned(),
        run_id: input.run_id.clone(),
        source_rate_hz: input.source_rate_hz,
        host_hz: input.host_hz,
        passed: failures.is_empty(),
        failure_codes: failures,
        scheduled_slots: input.scheduled_slots,
        displayed_slots,
        missed_slots,
        displayed_slot_ratio,
        interior_slots,
        fallback_slots,
        interval_count: raw_intervals_ns.len(),
        p50_ms,
        p50_ms_2dp,
        p95_ms,
        p99_ms,
        max_interval_ms,
        intervals_ge_16_67_ms,
        duplicate_timestamps,
        nonmonotonic_timestamps,
        failed_interval_indices,
        raw_intervals_ns,
        max_gpu_work_ms: max_gpu_ns as f64 / 1_000_000.0,
        max_submit_to_retire_ms: max_retire_ns as f64 / 1_000_000.0,
        gpu_budget_violations: gpu_violations,
        retire_budget_violations: retire_violations,
        snatchable_lock_stalls: input.snatchable_lock_stalls,
        dropped_trace_events: input.dropped_trace_events,
        swap_id_gaps: input.swap_id_gaps,
        uncorrelated_drawables: input.uncorrelated_drawables,
    }
}
