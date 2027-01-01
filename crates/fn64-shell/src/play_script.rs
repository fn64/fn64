//! Field-indexed JSON play-script replay and full real-play scorecard counters
//! for the release desktop app (`fn64-shell`).
//!
//! Replays the exact field-indexed JSON schemas used by `k10-probe` and
//! flagship play scripts (bare `[[buttons, x, y], ...]` arrays, stamped
//! `{"timing_stamp": ..., "pads": [...]}` objects, and compact hold-interval
//! objects) through the real windowed GPU presentation + live cpal audio path
//! without altering existing `--controller-replay` or `--field-replay` modes.

use fn64_boot_harness::field_replay::TIMING_REVISION;
use fn64_runtime::ContInput;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PLAY_REPORT_SCHEMA_V1: &str = "fn64.app-play-report.v1";

/// Maximum play-script length (15 minutes at 60 Hz, matching `tools/stage-d`).
pub const MAX_PLAY_SCRIPT_FIELDS: u64 = 54_000;

/// Maximum script file size read into memory (16 MiB).
const MAX_PLAY_SCRIPT_BYTES: u64 = 16 * 1024 * 1024;

/// Resolved CLI configuration for `--play-script` replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayScriptKnobs {
    pub script: PathBuf,
    pub report: Option<PathBuf>,
    pub fields: Option<u64>,
    pub play_window_start: Option<u64>,
    pub pin_fields: Vec<u64>,
}

/// Build stamp metadata embedded in the release app binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildIdentity {
    pub engine_sha: String,
    pub dirty: bool,
    pub build_stamped: bool,
}

impl BuildIdentity {
    pub fn current() -> Self {
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        let stamped = std::str::from_utf8(crate::ENGINE_REVISION)
            .ok()
            .filter(|s| !s.is_empty());
        #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
        let stamped: Option<&str> = None;
        Self::from_revisions(stamped, crate::cli::build_commit())
    }

    fn from_revisions(stamped_revision: Option<&str>, build_commit: Option<&str>) -> Self {
        let valid_stamped = stamped_revision.filter(|s| crate::cli::valid_revision(s));
        let engine_sha = valid_stamped
            .or(build_commit)
            .unwrap_or("unstamped")
            .to_owned();
        // Release and source-install builders stamp a clean engine revision;
        // unstamped dev builds report `dirty: true` fail-closed so local edits
        // cannot impersonate a clean release baseline.
        let (dirty, build_stamped) = if valid_stamped.is_some() {
            (false, true)
        } else {
            (true, false)
        };
        Self {
            engine_sha,
            dirty,
            build_stamped,
        }
    }
}

/// JSON timing stamp carried by stamped play scripts (exact wire schema as
/// `fn64_boot_harness::field_replay::TimingStamp`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlayTimingStamp {
    pub protocol: u16,
    pub timing_revision: String,
    pub policy_digest: String,
    pub raw_file_key: String,
}

/// Parsed field-indexed JSON play script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayScript {
    pads: Vec<(u16, i8, i8)>,
    sha256: String,
    provenance: &'static str,
    timing_stamp: Option<PlayTimingStamp>,
    pin_fields: BTreeSet<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StampedPadsDoc {
    timing_stamp: PlayTimingStamp,
    pads: Vec<(u16, i8, i8)>,
    #[serde(default)]
    pin_fields: Vec<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldEntry {
    from: u64,
    to: u64,
    buttons: u16,
    stick: [i8; 2],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldsDoc {
    fields: u64,
    holds: Vec<HoldEntry>,
    #[serde(default)]
    timing_stamp: Option<PlayTimingStamp>,
    #[serde(default)]
    pin_fields: Vec<u64>,
}

fn validate_timing_stamp(
    stamp: &PlayTimingStamp,
    expected_file_sha256: Option<&str>,
) -> io::Result<()> {
    let expected_protocol = fn64_runtime::multiplayer::wire::SIMULATION_PROTOCOL_VERSION;
    if stamp.protocol != expected_protocol {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "play script timing_stamp protocol mismatch: script has {}, build expects {expected_protocol}",
                stamp.protocol
            ),
        ));
    }
    let expected_clock = TIMING_REVISION;
    if stamp.timing_revision != expected_clock {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "play script timing_stamp timing_revision mismatch: script has {:?}, build expects {:?}",
                stamp.timing_revision, expected_clock
            ),
        ));
    }
    let valid_hex = |s: &str, len: usize| {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if !valid_hex(&stamp.policy_digest, 64) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "play script timing_stamp policy_digest must be 64 lowercase hex characters",
        ));
    }
    if !valid_hex(&stamp.raw_file_key, 12) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "play script timing_stamp raw_file_key must be 12 lowercase hex characters",
        ));
    }
    if let Some(file_sha) = expected_file_sha256 {
        if file_sha.len() < 12 || stamp.raw_file_key != file_sha[..12] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "play script timing_stamp raw_file_key {:?} does not match ROM file prefix {:?}",
                    stamp.raw_file_key,
                    &file_sha[..file_sha.len().min(12)]
                ),
            ));
        }
    }
    Ok(())
}

impl PlayScript {
    /// Load and validate a field-indexed JSON play script from `path`.
    ///
    /// Supports:
    /// 1. Bare JSON array `[[buttons, stick_x, stick_y], ...]` (`k10-probe` / `stage-d` format).
    /// 2. Stamped JSON object `{"timing_stamp": {...}, "pads": [...], "pin_fields": [...]}`.
    /// 3. Compact holds object `{"fields": N, "holds": [{"from": A, "to": B, "buttons": U, "stick": [X, Y]}], ...}`.
    pub fn load(path: &Path, expected_file_sha256: Option<&str>) -> io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("play script {} is not a regular file", path.display()),
            ));
        }
        if meta.len() > MAX_PLAY_SCRIPT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "play script {} exceeds maximum size ({} > {} bytes)",
                    path.display(),
                    meta.len(),
                    MAX_PLAY_SCRIPT_BYTES
                ),
            ));
        }
        let bytes = std::fs::read(path)?;
        Self::parse_bytes(&bytes, expected_file_sha256)
    }

    pub fn parse_bytes(bytes: &[u8], expected_file_sha256: Option<&str>) -> io::Result<Self> {
        let sha256 = format!("{:x}", Sha256::digest(bytes));
        let first = bytes.iter().find(|b| !b.is_ascii_whitespace()).copied();
        match first {
            Some(b'[') => {
                let pads: Vec<(u16, i8, i8)> = serde_json::from_slice(bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Self::from_parts(pads, sha256, "unstamped diagnostic input", None, Vec::new())
            }
            Some(b'{') => {
                let value: serde_json::Value = serde_json::from_slice(bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let obj = value.as_object().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "expected JSON object")
                })?;
                let has_pads = obj.contains_key("pads");
                let has_holds = obj.contains_key("holds");
                if has_pads && has_holds {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "play script cannot specify both `pads` and `holds`",
                    ));
                }
                if has_pads {
                    let doc: StampedPadsDoc = serde_json::from_value(value)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    validate_timing_stamp(&doc.timing_stamp, expected_file_sha256)?;
                    Self::from_parts(
                        doc.pads,
                        sha256,
                        "stamped script",
                        Some(doc.timing_stamp),
                        doc.pin_fields,
                    )
                } else if has_holds {
                    let doc: HoldsDoc = serde_json::from_value(value)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    if doc.fields == 0 || doc.fields > MAX_PLAY_SCRIPT_FIELDS {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "play script `fields` must be in 1..={MAX_PLAY_SCRIPT_FIELDS}, got {}",
                                doc.fields
                            ),
                        ));
                    }
                    let provenance = if let Some(stamp) = doc.timing_stamp.as_ref() {
                        validate_timing_stamp(stamp, expected_file_sha256)?;
                        "stamped holds script"
                    } else {
                        "unstamped holds script"
                    };
                    let mut pads = vec![(0u16, 0i8, 0i8); doc.fields as usize];
                    for (idx, hold) in doc.holds.iter().enumerate() {
                        if hold.from >= hold.to {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "play script hold #{idx} has invalid range {}..{} (require from < to)",
                                    hold.from, hold.to
                                ),
                            ));
                        }
                        if hold.from >= doc.fields {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "play script hold #{idx} starts at field {} beyond script length {}",
                                    hold.from, doc.fields
                                ),
                            ));
                        }
                        let end = hold.to.min(doc.fields) as usize;
                        for slot in &mut pads[hold.from as usize..end] {
                            *slot = (hold.buttons, hold.stick[0], hold.stick[1]);
                        }
                    }
                    Self::from_parts(pads, sha256, provenance, doc.timing_stamp, doc.pin_fields)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "play script object must contain either `pads` (with `timing_stamp`) or `holds` (with `fields`)",
                    ))
                }
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "play script must be a JSON array of [buttons, stick_x, stick_y] or a JSON object",
            )),
        }
    }

    fn from_parts(
        pads: Vec<(u16, i8, i8)>,
        sha256: String,
        provenance: &'static str,
        timing_stamp: Option<PlayTimingStamp>,
        pin_fields_raw: Vec<u64>,
    ) -> io::Result<Self> {
        if pads.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty play script",
            ));
        }
        let len = pads.len() as u64;
        if len > MAX_PLAY_SCRIPT_FIELDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("play script has {len} fields (maximum is {MAX_PLAY_SCRIPT_FIELDS})"),
            ));
        }
        let mut pin_fields = BTreeSet::new();
        for field in pin_fields_raw {
            if field == 0 || field > len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("play script pin field {field} out of range 1..={len}"),
                ));
            }
            pin_fields.insert(field);
        }
        Ok(Self {
            pads,
            sha256,
            provenance,
            timing_stamp,
            pin_fields,
        })
    }

    pub fn fields(&self) -> u64 {
        self.pads.len() as u64
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn provenance(&self) -> &'static str {
        self.provenance
    }

    pub fn timing_stamp(&self) -> Option<&PlayTimingStamp> {
        self.timing_stamp.as_ref()
    }

    pub fn pin_fields(&self) -> &BTreeSet<u64> {
        &self.pin_fields
    }

    /// Zero-based VI field lookup; returns neutral input past the end.
    pub fn input(&self, field_index: u64) -> ContInput {
        match usize::try_from(field_index)
            .ok()
            .and_then(|idx| self.pads.get(idx))
        {
            Some(&(button, stick_x, stick_y)) => ContInput {
                button,
                stick_x,
                stick_y,
            },
            None => ContInput::default(),
        }
    }

    /// Resolve effective target field count, play-window start field, and merged
    /// pin fields against CLI overrides.
    pub fn resolve_run_plan(
        &self,
        requested_fields: Option<u64>,
        requested_window_start: Option<u64>,
        extra_pin_fields: &[u64],
    ) -> io::Result<(u64, u64, BTreeSet<u64>)> {
        let total = self.fields();
        let target_fields = match requested_fields {
            Some(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--fields must be at least 1",
                ));
            }
            Some(n) if n > total => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("--fields {n} exceeds play script length {total}"),
                ));
            }
            Some(n) => n,
            None => total,
        };
        let mut pins: BTreeSet<u64> = self
            .pin_fields
            .iter()
            .copied()
            .filter(|&f| f <= target_fields)
            .collect();
        for &field in extra_pin_fields {
            if field == 0 || field > target_fields {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("--play-pin-fields entry {field} out of range 1..={target_fields}"),
                ));
            }
            pins.insert(field);
        }
        let play_start_field = match requested_window_start {
            Some(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--play-window-start must be at least 1",
                ));
            }
            Some(start) if start > target_fields => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "--play-window-start {start} exceeds target field count {target_fields}"
                    ),
                ));
            }
            Some(start) => start,
            None => pins.iter().next().copied().unwrap_or(1),
        };
        Ok((target_fields, play_start_field, pins))
    }
}

/// Parsed `--play-pin-fields` list wrapper for unambiguous clap parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinFieldList(pub Vec<u64>);

/// Parse a comma-separated `--play-pin-fields` argument (e.g. `"60,180,300"`).
pub fn parse_pin_fields_arg(raw: &str) -> Result<Vec<u64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        let field = token
            .parse::<u64>()
            .map_err(|_| format!("invalid pin field {token:?}: expected a positive integer"))?;
        if field == 0 {
            return Err("pin fields are 1-based VI field numbers (got 0)".to_owned());
        }
        out.push(field);
    }
    Ok(out)
}

pub fn parse_pin_field_list(raw: &str) -> Result<PinFieldList, String> {
    parse_pin_fields_arg(raw).map(PinFieldList)
}

/// Exact per-field emulation-thread timing statistics (milliseconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct EmulationTimingStats {
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
    pub mean: f64,
}

/// Exact frame-to-frame wall timing statistics (milliseconds) + worst-second FPS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct WallTimingStats {
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
    pub worst_second_fps: f64,
}

fn round3(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    (value * 1000.0).round() / 1000.0
}

fn round6(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn percentile_ns(sorted: &[u64], num: usize, den: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) * num) / den;
    sorted[idx] as f64 / 1_000_000.0
}

pub fn summarize_emulation_ns(samples_ns: &[u64]) -> EmulationTimingStats {
    if samples_ns.is_empty() {
        return EmulationTimingStats::default();
    }
    let mut sorted = samples_ns.to_vec();
    sorted.sort_unstable();
    let sum: u128 = sorted.iter().map(|&ns| u128::from(ns)).sum();
    let mean = (sum as f64 / sorted.len() as f64) / 1_000_000.0;
    EmulationTimingStats {
        p50: round3(percentile_ns(&sorted, 50, 100)),
        p95: round3(percentile_ns(&sorted, 95, 100)),
        max: round3(sorted[sorted.len() - 1] as f64 / 1_000_000.0),
        mean: round3(mean),
    }
}

/// Compute the minimum effective VI fields completed across every continuous
/// 1-second sliding window inside `timestamps_ns` (monotonically non-decreasing
/// completion instants in nanoseconds).
pub fn compute_worst_second_fps(timestamps_ns: &[u64]) -> f64 {
    const ONE_SEC_NS: u64 = 1_000_000_000;
    if timestamps_ns.len() < 2 {
        return 0.0;
    }
    let first = timestamps_ns[0];
    let last = *timestamps_ns.last().unwrap();
    let total = last.saturating_sub(first);
    if total == 0 {
        return 0.0;
    }
    if total < ONE_SEC_NS {
        let fps = (timestamps_ns.len() - 1) as f64 * (ONE_SEC_NS as f64 / total as f64);
        return round3(fps);
    }

    let mut worst = f64::INFINITY;
    let n = timestamps_ns.len();

    // Forward-anchored windows `[t[left], t[left] + 1s]`.
    let mut right = 0usize;
    for (left, &t_left) in timestamps_ns.iter().enumerate() {
        let end = t_left.saturating_add(ONE_SEC_NS);
        if end > last {
            break;
        }
        while right + 1 < n && timestamps_ns[right + 1] <= end {
            right += 1;
        }
        let whole = (right - left) as f64;
        let frac = if right + 1 < n && timestamps_ns[right] < end {
            let span = timestamps_ns[right + 1].saturating_sub(timestamps_ns[right]);
            if span > 0 {
                end.saturating_sub(timestamps_ns[right]) as f64 / span as f64
            } else {
                0.0
            }
        } else {
            0.0
        };
        worst = worst.min(whole + frac);
    }

    // Backward-anchored windows `[t[right] - 1s, t[right]]`.
    let mut left = 0usize;
    for (right, &t_right) in timestamps_ns.iter().enumerate() {
        if t_right.saturating_sub(first) < ONE_SEC_NS {
            continue;
        }
        let start = t_right - ONE_SEC_NS;
        while left + 1 < right && timestamps_ns[left + 1] <= start {
            left += 1;
        }
        let frac = if left < right && timestamps_ns[left] < start {
            let span = timestamps_ns[left + 1].saturating_sub(timestamps_ns[left]);
            if span > 0 {
                start.saturating_sub(timestamps_ns[left]) as f64 / span as f64
            } else {
                0.0
            }
        } else {
            0.0
        };
        let fields_in_window = (right - left) as f64 - frac;
        worst = worst.min(fields_in_window.max(0.0));
    }

    if worst.is_finite() {
        round3(worst)
    } else {
        0.0
    }
}

pub fn summarize_wall_timestamps(
    timestamps_ns: &[u64],
    fallback_emulation_ns: &[u64],
) -> WallTimingStats {
    let intervals: Vec<u64> = if timestamps_ns.len() >= 2 {
        timestamps_ns
            .windows(2)
            .map(|w| w[1].saturating_sub(w[0]))
            .collect()
    } else {
        fallback_emulation_ns.to_vec()
    };
    if intervals.is_empty() {
        return WallTimingStats::default();
    }
    let mut sorted = intervals;
    sorted.sort_unstable();
    WallTimingStats {
        p50: round3(percentile_ns(&sorted, 50, 100)),
        p95: round3(percentile_ns(&sorted, 95, 100)),
        max: round3(sorted[sorted.len() - 1] as f64 / 1_000_000.0),
        worst_second_fps: compute_worst_second_fps(timestamps_ns),
    }
}

/// Shared host-side audio play metrics wired into `FastForwardAudioBackend`.
///
/// Tracks exact guest AI-idle silence duration queued through
/// `AudioBackend::queue_idle_silence` and active AI DMA activity without ever
/// touching the realtime audio callback thread.
#[derive(Debug)]
pub struct AudioPlayMetrics {
    guest_rate_num: AtomicU64,
    guest_rate_den: AtomicU64,
    channels: AtomicU32,
    ever_activated: AtomicBool,
    in_idle_gap: AtomicBool,
    active_dma_events: AtomicU64,
    idle_silence_frames: AtomicU64,
    idle_silence_state: Mutex<IdleSilenceAccumulator>,
}

#[derive(Debug, Default)]
struct IdleSilenceAccumulator {
    total_ns: u64,
    remainder: u128,
}

impl Default for AudioPlayMetrics {
    fn default() -> Self {
        Self {
            guest_rate_num: AtomicU64::new(32_000),
            guest_rate_den: AtomicU64::new(1),
            channels: AtomicU32::new(2),
            ever_activated: AtomicBool::new(false),
            in_idle_gap: AtomicBool::new(false),
            active_dma_events: AtomicU64::new(0),
            idle_silence_frames: AtomicU64::new(0),
            idle_silence_state: Mutex::new(IdleSilenceAccumulator::default()),
        }
    }
}

impl AudioPlayMetrics {
    pub fn on_create(&self, sample_rate_hz: u32, channels: u16) {
        self.guest_rate_num
            .store(u64::from(sample_rate_hz.max(1)), Ordering::Release);
        self.guest_rate_den.store(1, Ordering::Release);
        self.channels
            .store(u32::from(channels.max(1)), Ordering::Release);
        self.ever_activated.store(false, Ordering::Release);
        self.in_idle_gap.store(false, Ordering::Release);
    }

    pub fn on_set_frequency(&self, sample_rate_hz: u32) {
        if sample_rate_hz > 0 {
            self.guest_rate_num
                .store(u64::from(sample_rate_hz), Ordering::Release);
            self.guest_rate_den.store(1, Ordering::Release);
        }
    }

    pub fn on_set_sample_period(&self, period: fn64_runtime::device::AiSamplePeriod) {
        let num = u64::from(period.video_clock_hz());
        let den = u64::from(period.dacrate_plus_one());
        if num > 0 && den > 0 {
            self.guest_rate_num.store(num, Ordering::Release);
            self.guest_rate_den.store(den, Ordering::Release);
        }
    }

    pub fn on_active_audio(&self) {
        self.in_idle_gap.store(false, Ordering::Release);
        self.active_dma_events.fetch_add(1, Ordering::AcqRel);
    }

    pub fn on_dma_started(&self) {
        self.ever_activated.store(true, Ordering::Release);
        self.in_idle_gap.store(false, Ordering::Release);
        self.active_dma_events.fetch_add(1, Ordering::AcqRel);
    }

    pub fn on_restart_timeline(&self) {
        self.ever_activated.store(false, Ordering::Release);
        self.in_idle_gap.store(false, Ordering::Release);
    }

    /// Record `guest_frames` of AI-idle silence delivered via `queue_idle_silence`.
    pub fn on_idle_silence(&self, guest_frames: usize) {
        if guest_frames == 0 {
            return;
        }
        self.in_idle_gap.store(true, Ordering::Release);
        self.idle_silence_frames
            .fetch_add(guest_frames as u64, Ordering::AcqRel);
        let rate_num = u128::from(self.guest_rate_num.load(Ordering::Acquire).max(1));
        let rate_den = u128::from(self.guest_rate_den.load(Ordering::Acquire).max(1));
        let mut acc = self
            .idle_silence_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let numer = (guest_frames as u128)
            .saturating_mul(1_000_000_000)
            .saturating_mul(rate_den)
            .saturating_add(acc.remainder);
        let ns = u64::try_from(numer / rate_num).unwrap_or(u64::MAX);
        acc.remainder = numer % rate_num;
        acc.total_ns = acc.total_ns.saturating_add(ns);
    }

    pub fn ever_activated(&self) -> bool {
        self.ever_activated.load(Ordering::Acquire)
    }

    pub fn in_idle_gap(&self) -> bool {
        self.in_idle_gap.load(Ordering::Acquire)
    }

    pub fn active_dma_events(&self) -> u64 {
        self.active_dma_events.load(Ordering::Acquire)
    }

    pub fn idle_silence_frames(&self) -> u64 {
        self.idle_silence_frames.load(Ordering::Acquire)
    }

    pub fn idle_silence_ns(&self) -> u64 {
        self.idle_silence_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_ns
    }

    pub fn channels(&self) -> u32 {
        self.channels.load(Ordering::Acquire).max(1)
    }
}

/// Dimension-bound 64-bit FNV-1a digest over `(width, height, rgba8)` bytes.
pub fn fnv1a_64_dimensioned(width: u32, height: u32, rgba8: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in width
        .to_be_bytes()
        .into_iter()
        .chain(height.to_be_bytes())
        .chain(rgba8.iter().copied())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub fn hash_rgba8(width: u32, height: u32, rgba8: &[u8]) -> String {
    format!("{:016x}", fnv1a_64_dimensioned(width, height, rgba8))
}

/// Final audio accounting emitted in the play-script JSON report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioReportSummary {
    pub audio_enabled: bool,
    pub audio_stream_hz: Option<u32>,
    pub audio_callbacks: u64,
    pub audio_underrun_slots: u64,
    pub audio_underrun_ms: f64,
    pub audio_idle_silence_ms: f64,
    pub audio_active_underrun_slots: u64,
    pub audio_idle_underrun_slots: u64,
    pub audio_contention_slots: u64,
    pub audio_dropped_slots: u64,
    pub audio_unobserved_underrun_slots: u64,
    pub audio_observation_drops: u64,
}

/// Separates AI-idle gaps from real active-audio glitches over a play-script run.
///
/// Conservation invariants:
/// - `total_underrun_slots == active_underrun_slots + idle_underrun_slots`
/// - `active_underrun_slots >= contention_slots` (cumulative contention is
///   reconciled independently of field-level idle state)
/// - Any unobserved underrun slots (e.g. from observation ring overflow) are
///   counted in `unobserved_underrun_slots` and attributed fail-closed to
///   `active`, never silently bucketed into `idle`.
/// - Sealing at the final completed field isolates the scorecard from the
///   post-run presentation drain window.
#[derive(Debug)]
pub struct AudioUnderrunTracker {
    metrics: Option<Arc<AudioPlayMetrics>>,
    audio_enabled: bool,
    start_health: Option<fn64_audio::AudioStreamHealth>,
    start_idle_ns: u64,
    last_underrun_slots: u64,
    last_contention_slots: u64,
    last_active_dma_events: u64,
    last_idle_frames: u64,
    active_underrun_slots: u64,
    idle_underrun_slots: u64,
    unobserved_underrun_slots: u64,
    observation_drops: u64,
    pending_obs: VecDeque<(fn64_audio::AudioUnderrunReason, u64, bool)>,
    sealed_cut: Option<(Option<fn64_audio::AudioStreamHealth>, Option<u32>, u64)>,
}

impl AudioUnderrunTracker {
    pub fn new(
        audio_enabled: bool,
        metrics: Option<Arc<AudioPlayMetrics>>,
        initial_health: Option<fn64_audio::AudioStreamHealth>,
    ) -> Self {
        let start_underrun = initial_health.map_or(0, |h| h.underrun_sample_slots.get());
        let start_contention = initial_health.map_or(0, |h| h.contention_sample_slots.get());
        let (start_idle_ns, last_active_dma_events, last_idle_frames) =
            metrics.as_ref().map_or((0, 0, 0), |m| {
                (
                    m.idle_silence_ns(),
                    m.active_dma_events(),
                    m.idle_silence_frames(),
                )
            });
        Self {
            metrics,
            audio_enabled,
            start_health: initial_health,
            start_idle_ns,
            last_underrun_slots: start_underrun,
            last_contention_slots: start_contention,
            last_active_dma_events,
            last_idle_frames,
            active_underrun_slots: 0,
            idle_underrun_slots: 0,
            unobserved_underrun_slots: 0,
            observation_drops: 0,
            pending_obs: VecDeque::new(),
            sealed_cut: None,
        }
    }

    /// Observe one completed VI field's audio stream health and drained
    /// callback underrun observations.
    ///
    /// Callers must snapshot `health` BEFORE draining `observations`: the
    /// audio callback pushes the observation before incrementing the health
    /// atomics, so draining second guarantees every slot counted in `health`
    /// already has its observation enqueued (unless `dropped_observations > 0`),
    /// while any observation from an in-flight callback whose health atomic
    /// has not yet incremented carries forward in `pending_obs` to the next
    /// field's `delta_slots`.
    pub fn observe_field(
        &mut self,
        health: Option<fn64_audio::AudioStreamHealth>,
        observations: &[fn64_audio::AudioUnderrunObservation],
        dropped_observations: u64,
        ai_busy: bool,
    ) {
        if self.sealed_cut.is_some() {
            return;
        }
        self.observation_drops = self.observation_drops.saturating_add(dropped_observations);
        let Some(health) = health else {
            return;
        };
        if self.start_health.is_none() {
            self.start_health = Some(health);
            self.last_underrun_slots = health.underrun_sample_slots.get();
            self.last_contention_slots = health.contention_sample_slots.get();
            return;
        }
        let now_slots = health.underrun_sample_slots.get();
        let now_contention = health.contention_sample_slots.get();
        let delta_slots = now_slots.saturating_sub(self.last_underrun_slots);
        let delta_contention = now_contention.saturating_sub(self.last_contention_slots);
        self.last_underrun_slots = now_slots;
        self.last_contention_slots = now_contention;

        let (ever_activated, in_idle_gap, delta_active_dmas, delta_idle_frames) =
            if let Some(m) = &self.metrics {
                let active_now = m.active_dma_events();
                let idle_now = m.idle_silence_frames();
                let da = active_now.saturating_sub(self.last_active_dma_events);
                let di = idle_now.saturating_sub(self.last_idle_frames);
                self.last_active_dma_events = active_now;
                self.last_idle_frames = idle_now;
                (m.ever_activated(), m.in_idle_gap(), da, di)
            } else {
                (ai_busy, false, u64::from(ai_busy), 0)
            };

        // Only a strictly AI-idle window (before first active AI DMA, or with
        // zero active AI DMA events, AI FIFO not busy, and idle-silence state
        // active) may classify explicitly observed RingEmpty/RingShort underruns
        // as idle-gap slots. ProducerContention and unobserved slots are NEVER
        // classified as idle.
        let pure_idle_ai = !ever_activated
            || (delta_active_dmas == 0 && !ai_busy && (delta_idle_frames > 0 || in_idle_gap));

        for obs in observations {
            let missing = obs
                .requested_sample_slots
                .get()
                .saturating_sub(obs.delivered_sample_slots.get());
            if missing > 0 {
                self.pending_obs.push_back((obs.reason, missing, pure_idle_ai));
            }
        }

        if delta_slots == 0 {
            return;
        }

        let mut attributed_active = 0u64;
        let mut attributed_idle = 0u64;
        let mut obs_sum = 0u64;
        let mut obs_contention = 0u64;
        while obs_sum < delta_slots {
            let Some((reason, missing, obs_pure_idle)) = self.pending_obs.pop_front() else {
                break;
            };
            let room = delta_slots - obs_sum;
            let credit = missing.min(room);
            if missing > credit {
                self.pending_obs
                    .push_front((reason, missing - credit, obs_pure_idle));
            }
            obs_sum += credit;
            match reason {
                fn64_audio::AudioUnderrunReason::ProducerContention => {
                    obs_contention += credit;
                    attributed_active += credit;
                }
                fn64_audio::AudioUnderrunReason::RingEmpty
                | fn64_audio::AudioUnderrunReason::RingShort => {
                    if obs_pure_idle {
                        attributed_idle += credit;
                    } else {
                        attributed_active += credit;
                    }
                }
            }
        }
        // Reconcile cumulative contention independently of field-level idle state.
        let unobserved_after_obs = delta_slots.saturating_sub(obs_sum);
        let unobserved_contention = delta_contention
            .saturating_sub(obs_contention)
            .min(unobserved_after_obs);
        attributed_active += unobserved_contention;

        // Fail closed on any remaining unobserved underrun slots: never silently
        // hide unexplained observation loss inside idle buckets.
        let unexplained = unobserved_after_obs.saturating_sub(unobserved_contention);
        if unexplained > 0 {
            self.unobserved_underrun_slots =
                self.unobserved_underrun_slots.saturating_add(unexplained);
            attributed_active += unexplained;
        }
        self.active_underrun_slots += attributed_active;
        self.idle_underrun_slots += attributed_idle;
    }

    /// Freeze the audio measurement boundary strictly at the final completed
    /// VI field, before the 250 ms post-run presentation drain window begins.
    pub fn seal_at_final_field(
        &mut self,
        final_health: Option<fn64_audio::AudioStreamHealth>,
        stream_hz: Option<u32>,
    ) {
        if self.sealed_cut.is_some() {
            return;
        }
        let idle_ns = self
            .metrics
            .as_ref()
            .map_or(0, |m| m.idle_silence_ns().saturating_sub(self.start_idle_ns));
        self.sealed_cut = Some((final_health, stream_hz, idle_ns));
    }

    pub fn finalize(
        &self,
        fallback_health: Option<fn64_audio::AudioStreamHealth>,
        fallback_stream_hz: Option<u32>,
    ) -> AudioReportSummary {
        let channels = self.metrics.as_ref().map_or(2, |m| m.channels());
        let (final_health, stream_hz, idle_silence_ns) = match self.sealed_cut {
            Some(sealed) => sealed,
            None => (
                fallback_health,
                fallback_stream_hz,
                self.metrics
                    .as_ref()
                    .map_or(0, |m| m.idle_silence_ns().saturating_sub(self.start_idle_ns)),
            ),
        };
        let (callbacks, total_slots, contention_slots, dropped_slots) =
            match (self.start_health, final_health) {
                (Some(start), Some(end)) => (
                    end.callbacks.saturating_sub(start.callbacks),
                    end.underrun_sample_slots
                        .get()
                        .saturating_sub(start.underrun_sample_slots.get()),
                    end.contention_sample_slots
                        .get()
                        .saturating_sub(start.contention_sample_slots.get()),
                    end.dropped_sample_slots
                        .get()
                        .saturating_sub(start.dropped_sample_slots.get()),
                ),
                (None, Some(end)) => (
                    end.callbacks,
                    end.underrun_sample_slots.get(),
                    end.contention_sample_slots.get(),
                    end.dropped_sample_slots.get(),
                ),
                _ => (0, 0, 0, 0),
            };
        // Reconcile any slots observed between the last field and the sealed cut
        // (zero when `seal_at_final_field` is called right after the final field).
        let tracked = self.active_underrun_slots + self.idle_underrun_slots;
        let extra = total_slots.saturating_sub(tracked);
        let active_slots = (self.active_underrun_slots + extra).max(contention_slots).min(total_slots);
        let idle_slots = total_slots.saturating_sub(active_slots);
        let underrun_ms = match stream_hz {
            Some(hz) if hz > 0 => {
                total_slots as f64 * 1000.0 / (f64::from(hz) * f64::from(channels))
            }
            _ => 0.0,
        };
        AudioReportSummary {
            audio_enabled: self.audio_enabled,
            audio_stream_hz: stream_hz,
            audio_callbacks: callbacks,
            audio_underrun_slots: total_slots,
            audio_underrun_ms: round3(underrun_ms),
            audio_idle_silence_ms: round3(idle_silence_ns as f64 / 1_000_000.0),
            audio_active_underrun_slots: active_slots,
            audio_idle_underrun_slots: idle_slots,
            audio_contention_slots: contention_slots,
            audio_dropped_slots: dropped_slots,
            audio_unobserved_underrun_slots: self.unobserved_underrun_slots + extra,
            audio_observation_drops: self.observation_drops,
        }
    }
}

/// Window visibility & foreground focus tracker ensuring hidden, occluded,
/// minimized, or background/unfocused runs are latched and discarded.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VisibilityTracker {
    ever_opened: bool,
    initial_epoch: Option<u64>,
    last_focused: Option<bool>,
    occluded_fields: u64,
    occlusion_transitions: u64,
    unfocused_fields: u64,
    focus_loss_transitions: u64,
    any_occluded_observation: bool,
    any_unfocused_observation: bool,
    submitted_presents: u64,
}

impl VisibilityTracker {
    pub fn observe_ui(
        &mut self,
        window_open: bool,
        occluded: bool,
        minimized: bool,
        focused: bool,
        epoch: u64,
    ) {
        if !window_open {
            if self.ever_opened {
                self.any_occluded_observation = true;
            }
            return;
        }
        self.ever_opened = true;
        if !focused {
            self.any_unfocused_observation = true;
            if self.last_focused != Some(false) {
                self.focus_loss_transitions += 1;
            }
        }
        self.last_focused = Some(focused);
        if let Some(first) = self.initial_epoch {
            if epoch > first {
                self.occlusion_transitions = epoch - first;
            }
        } else {
            self.initial_epoch = Some(epoch);
        }
        if occluded || minimized {
            self.any_occluded_observation = true;
        }
    }

    pub fn observe_field(
        &mut self,
        window_open: bool,
        occluded: bool,
        minimized: bool,
        focused: bool,
        epoch: u64,
    ) {
        self.observe_ui(window_open, occluded, minimized, focused, epoch);
        if !window_open || occluded || minimized {
            self.occluded_fields += 1;
        }
        if !window_open || !focused {
            self.unfocused_fields += 1;
        }
    }

    pub fn note_submitted_present(&mut self) {
        self.submitted_presents += 1;
    }

    pub fn window_visible_all_seconds(&self) -> bool {
        self.ever_opened
            && self.submitted_presents > 0
            && self.occluded_fields == 0
            && self.unfocused_fields == 0
            && !self.any_occluded_observation
            && !self.any_unfocused_observation
            && self.occlusion_transitions == 0
            && self.focus_loss_transitions == 0
    }

    pub fn occluded_fields(&self) -> u64 {
        self.occluded_fields
    }

    pub fn occlusion_transitions(&self) -> u64 {
        self.occlusion_transitions
    }

    pub fn unfocused_fields(&self) -> u64 {
        self.unfocused_fields
    }

    pub fn focus_loss_transitions(&self) -> u64 {
        self.focus_loss_transitions
    }

    pub fn submitted_presents(&self) -> u64 {
        self.submitted_presents
    }
}

/// Native instruction share breakdown emitted in the play-script report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NativeShareSummary {
    pub play_start_field: u64,
    pub play_end_field: u64,
    pub canonical_instructions: u64,
    pub batched_idle_instructions: u64,
    pub native_instructions: u64,
    pub play_native_instructions: u64,
    pub play_non_idle_instructions: u64,
    pub dynamic_instructions: u64,
    pub idle_instructions: u64,
    pub non_idle_instructions: u64,
    pub play_native_share: f64,
    pub non_idle_native_share: f64,
    pub native_by_origin: BTreeMap<String, u64>,
}

/// Compute exact full-run `non_idle_native_share` and play-window
/// `play_native_share` using the authoritative `batched_idle_instructions`
/// counter (so individually stepped dynamic words are never misclassified as
/// idle) and exact `[play_start_field ..= play_end_field]` boundary snapshots
/// (excluding pre-window boot work from `play_native_share`).
#[allow(clippy::too_many_arguments)]
pub fn compute_windowed_native_shares(
    play_start_field: u64,
    play_end_field: u64,
    total_canonical: u64,
    total_batched_idle: u64,
    start_canonical: u64,
    start_batched_idle: u64,
    total_native: u64,
    play_native: u64,
    native_by_origin: BTreeMap<String, u64>,
) -> NativeShareSummary {
    let clamped_total_idle = total_batched_idle.min(total_canonical);
    let total_active = total_canonical
        .saturating_sub(clamped_total_idle)
        .max(total_native);
    let canonical_instructions = total_active.saturating_add(clamped_total_idle);
    let dynamic_instructions = total_active.saturating_sub(total_native);

    let clamped_start_idle = start_batched_idle.min(start_canonical);
    let pre_native = total_native.saturating_sub(play_native);
    let start_active = start_canonical
        .saturating_sub(clamped_start_idle)
        .max(pre_native)
        .min(total_active);
    let (play_native_instructions, play_non_idle_instructions) = if play_end_field < play_start_field
    {
        (0, 0)
    } else if play_start_field <= 1 {
        (total_native, total_active)
    } else {
        (
            play_native,
            total_active.saturating_sub(start_active).max(play_native),
        )
    };

    let non_idle_native_share = if total_active > 0 {
        round6((total_native as f64 / total_active as f64).clamp(0.0, 1.0))
    } else {
        0.0
    };
    let play_native_share = if play_non_idle_instructions > 0 {
        round6((play_native_instructions as f64 / play_non_idle_instructions as f64).clamp(0.0, 1.0))
    } else {
        0.0
    };
    NativeShareSummary {
        play_start_field,
        play_end_field,
        canonical_instructions,
        batched_idle_instructions: clamped_total_idle,
        native_instructions: total_native,
        play_native_instructions,
        play_non_idle_instructions,
        dynamic_instructions,
        idle_instructions: clamped_total_idle,
        non_idle_instructions: total_active,
        play_native_share,
        non_idle_native_share,
        native_by_origin,
    }
}

/// Build `NativeShareSummary` from pre-window and play-window `CpuRunReceipt`s
/// plus authoritative `canonical` and `batched_idle_instructions` snapshots.
#[cfg(any(fn64_runtime_rom, fn64_cpu_runtime))]
#[allow(clippy::too_many_arguments)]
pub fn native_share_from_window_receipts(
    play_start_field: u64,
    play_end_field: u64,
    total_canonical: u64,
    total_batched_idle: u64,
    start_canonical: u64,
    start_batched_idle: u64,
    pre_receipt: Option<&fn64_cpu_runtime::CpuRunReceipt>,
    play_receipt: Option<&fn64_cpu_runtime::CpuRunReceipt>,
) -> NativeShareSummary {
    let pre_native = pre_receipt.map_or(0, |r| r.counts().native.total_instructions());
    let play_native = play_receipt.map_or(0, |r| r.counts().native.total_instructions());
    let total_native = pre_native.saturating_add(play_native);
    let mut native_by_origin = BTreeMap::new();
    for origin in fn64_cpu_runtime::CodeOrigin::ALL {
        let count = pre_receipt.map_or(0, |r| r.counts().native.origin(origin).instructions)
            .saturating_add(
                play_receipt.map_or(0, |r| r.counts().native.origin(origin).instructions),
            );
        native_by_origin.insert(origin.as_str().to_owned(), count);
    }
    compute_windowed_native_shares(
        play_start_field,
        play_end_field,
        total_canonical,
        total_batched_idle,
        start_canonical,
        start_batched_idle,
        total_native,
        play_native,
        native_by_origin,
    )
}

/// Lazy readback handle or precomputed digest for the exact image currently
/// staged on the presenter, so `FrameChoice::Hold` / `Stage::Keep` pin fields
/// always hash the displayed picture rather than an unpresented incoming buffer.
#[derive(Clone)]
pub enum StagedPinImage {
    Resident {
        width: u32,
        height: u32,
        image: Arc<dyn fn64_render::ResidentPresentationImage>,
    },
    PreHashed(String),
}

impl std::fmt::Debug for StagedPinImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resident { width, height, .. } => f
                .debug_struct("Resident")
                .field("width", width)
                .field("height", height)
                .finish(),
            Self::PreHashed(digest) => f.debug_tuple("PreHashed").field(digest).finish(),
        }
    }
}

impl StagedPinImage {
    pub fn digest(&self) -> Option<String> {
        match self {
            Self::Resident {
                width,
                height,
                image,
            } => image
                .read_rgba8()
                .ok()
                .map(|px| hash_rgba8(*width, *height, &px)),
            Self::PreHashed(digest) => Some(digest.clone()),
        }
    }

    fn resolve_and_cache(&mut self) -> Option<String> {
        match self {
            Self::PreHashed(digest) => Some(digest.clone()),
            Self::Resident {
                width,
                height,
                image,
            } => {
                let digest = image
                    .read_rgba8()
                    .ok()
                    .map(|px| hash_rgba8(*width, *height, &px))?;
                *self = Self::PreHashed(digest.clone());
                Some(digest)
            }
        }
    }
}

/// Deterministic picture digests (1x native + optional 4x/HD enhanced)
/// captured for one requested pin field after `GeometryPlayback::select`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedPictureHash {
    pub field_number: u64,
    pub native_hash: Option<String>,
    pub hd_hash: Option<String>,
}

/// Per-frame picture metadata attached to `PreparedRecord` on `fn64-emu` and
/// counted strictly on `Shell::on_present_report` when the frame is actually
/// submitted to the visible game surface.
#[derive(Debug, Clone)]
pub struct PreparedPlayPicture {
    pub native_signature: Option<((u32, u32), u64)>,
    pub resident_signature: Option<(u32, u32, u32, u64)>,
    pub is_hd: bool,
    pub is_widescreen: bool,
    pub staged_native: Option<StagedPinImage>,
    pub staged_hd: Option<StagedPinImage>,
    pub pins: Vec<PinnedPictureHash>,
}

impl PreparedPlayPicture {
    /// Carry the staged picture identity and any pending pin digests when a
    /// `Stage::Keep` frame replaces an unpresented `older` frame in the mailbox
    /// or window pending slot and adopts `older`'s exact stage.
    pub fn carry_stage_from(&mut self, older: &Self) {
        self.native_signature = older.native_signature;
        self.resident_signature = older.resident_signature;
        self.is_hd = older.is_hd;
        self.is_widescreen = older.is_widescreen;
        self.staged_native = older.staged_native.clone();
        self.staged_hd = older.staged_hd.clone();
        if !self.pins.is_empty() {
            let older_native = older
                .staged_native
                .as_ref()
                .and_then(StagedPinImage::digest);
            let older_hd = older
                .is_hd
                .then(|| older.staged_hd.as_ref().and_then(StagedPinImage::digest))
                .flatten();
            for pin in &mut self.pins {
                pin.native_hash = older_native.clone();
                pin.hd_hash = older_hd.clone();
            }
        }
        if !older.pins.is_empty() {
            let mut merged = older.pins.clone();
            merged.extend(self.pins.iter().cloned());
            self.pins = merged;
        }
    }
}

/// Tracks the exact picture currently staged on the presenter so that
/// `FrameChoice::Hold` / `Stage::Keep` pin fields cannot read an unpresented
/// incoming VI framebuffer.
#[derive(Debug, Default)]
pub struct StagedPlayPicture {
    native_source: Option<StagedPinImage>,
    hd_source: Option<StagedPinImage>,
    native_signature: Option<((u32, u32), u64)>,
    resident_signature: Option<(u32, u32, u32, u64)>,
}

impl StagedPlayPicture {
    /// Record a freshly staged `PresentedPostViField` (`FrameChoice::Buffered`
    /// or `FrameChoice::Current` with `PostVi`).
    pub fn stage_post_vi_field(
        &mut self,
        field: &fn64_render::PresentedPostViField,
        field_number: u64,
        swap_count: u64,
        is_pin: bool,
        is_hd: bool,
        is_widescreen: bool,
    ) -> PreparedPlayPicture {
        let mut pin_hd_hash: Option<String> = None;
        if is_hd {
            if let Ok(image) = field.presentation_geometry() {
                if is_pin {
                    pin_hd_hash = image
                        .try_rgba8()
                        .ok()
                        .map(|px| hash_rgba8(image.width(), image.height(), px));
                }
                self.hd_source = if let Some(digest) = pin_hd_hash.as_ref() {
                    Some(StagedPinImage::PreHashed(digest.clone()))
                } else if let Some(res) = image.resident_image() {
                    Some(StagedPinImage::Resident {
                        width: image.width(),
                        height: image.height(),
                        image: Arc::clone(res),
                    })
                } else {
                    image
                        .try_rgba8()
                        .ok()
                        .map(|px| StagedPinImage::PreHashed(hash_rgba8(image.width(), image.height(), px)))
                };
            } else {
                self.hd_source = None;
            }
        } else {
            self.hd_source = None;
        }

        let (native_signature, resident_signature, pin_native_hash, native_source) =
            if is_pin || field.resident_image().is_none() {
                if let Ok(px) = field.try_rgba8() {
                    let h = fnv1a_64_dimensioned(field.width(), field.height(), px);
                    let digest = format!("{h:016x}");
                    (
                        Some(((field.width(), field.height()), h)),
                        None,
                        is_pin.then(|| digest.clone()),
                        Some(StagedPinImage::PreHashed(digest)),
                    )
                } else {
                    let origin = field
                        .presentation()
                        .scanout
                        .registers()
                        .map_or(0, |r| r.origin());
                    (
                        None,
                        Some((origin, field.width(), field.height(), swap_count)),
                        None,
                        field.resident_image().map(|res| StagedPinImage::Resident {
                            width: field.width(),
                            height: field.height(),
                            image: Arc::clone(res),
                        }),
                    )
                }
            } else {
                let origin = field
                    .presentation()
                    .scanout
                    .registers()
                    .map_or(0, |r| r.origin());
                (
                    None,
                    Some((origin, field.width(), field.height(), swap_count)),
                    None,
                    field.resident_image().map(|res| StagedPinImage::Resident {
                        width: field.width(),
                        height: field.height(),
                        image: Arc::clone(res),
                    }),
                )
            };

        self.native_signature = native_signature;
        self.resident_signature = resident_signature;
        self.native_source = native_source;

        let pins = if is_pin {
            vec![PinnedPictureHash {
                field_number,
                native_hash: pin_native_hash,
                hd_hash: pin_hd_hash,
            }]
        } else {
            Vec::new()
        };
        PreparedPlayPicture {
            native_signature,
            resident_signature,
            is_hd,
            is_widescreen,
            staged_native: self.native_source.clone(),
            staged_hd: self.hd_source.clone(),
            pins,
        }
    }

    /// Record a freshly staged host `Stage::Native` RGBA8888 buffer.
    pub fn stage_native_rgba(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
        field_number: u64,
        is_pin: bool,
        is_widescreen: bool,
    ) -> PreparedPlayPicture {
        self.hd_source = None;
        let h = fnv1a_64_dimensioned(width, height, rgba);
        let digest = format!("{h:016x}");
        let native_signature = Some(((width, height), h));
        self.native_signature = native_signature;
        self.resident_signature = None;
        self.native_source = Some(StagedPinImage::PreHashed(digest.clone()));
        let pins = if is_pin {
            vec![PinnedPictureHash {
                field_number,
                native_hash: Some(digest),
                hd_hash: None,
            }]
        } else {
            Vec::new()
        };
        PreparedPlayPicture {
            native_signature,
            resident_signature: None,
            is_hd: false,
            is_widescreen,
            staged_native: self.native_source.clone(),
            staged_hd: None,
            pins,
        }
    }

    /// Emit metadata for `FrameChoice::Hold` / `Stage::Keep`. Takes no incoming
    /// framebuffer so a held pin field can only hash the actually displayed
    /// staged picture.
    pub fn hold_staged(
        &mut self,
        field_number: u64,
        is_pin: bool,
        is_hd: bool,
        is_widescreen: bool,
    ) -> PreparedPlayPicture {
        let pins = if is_pin {
            let pin_native_hash = self
                .native_source
                .as_mut()
                .and_then(StagedPinImage::resolve_and_cache);
            let pin_hd_hash = is_hd
                .then(|| {
                    self.hd_source
                        .as_mut()
                        .and_then(StagedPinImage::resolve_and_cache)
                })
                .flatten();
            vec![PinnedPictureHash {
                field_number,
                native_hash: pin_native_hash,
                hd_hash: pin_hd_hash,
            }]
        } else {
            Vec::new()
        };
        PreparedPlayPicture {
            native_signature: self.native_signature,
            resident_signature: self.resident_signature,
            is_hd,
            is_widescreen,
            staged_native: self.native_source.clone(),
            staged_hd: is_hd.then(|| self.hd_source.clone()).flatten(),
            pins,
        }
    }
}

/// Complete real-play JSON scorecard emitted by `--play-report <PATH>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayReport {
    pub schema: String,
    pub outcome: String,
    pub engine_sha: String,
    pub dirty: bool,
    pub build_stamped: bool,
    pub platform: String,
    pub arch: String,
    pub gpu_backend: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_adapter: Option<String>,
    pub active_renderer: String,
    pub engine_mode: String,
    pub execution_lane: String,
    pub rom_sha256: String,
    pub play_script_sha256: String,
    pub input_provenance: String,
    pub scale: u32,
    pub msaa: String,
    pub widescreen: String,
    pub texture_pack_active: bool,
    pub texture_pack_overrides: u64,
    pub target_fields: u64,
    pub play_start_field: u64,
    pub play_end_field: u64,
    pub fields_run: u64,
    pub unique_presents: u64,
    pub submitted_presents: u64,
    pub window_visible_all_seconds: bool,
    pub occluded_fields: u64,
    pub occlusion_transitions: u64,
    pub unfocused_fields: u64,
    pub focus_loss_transitions: u64,
    pub emulation_ms: EmulationTimingStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emulation_cpu_ms: Option<EmulationTimingStats>,
    pub wall_ms: WallTimingStats,
    pub canonical_instructions: u64,
    pub batched_idle_instructions: u64,
    pub native_instructions: u64,
    pub play_native_instructions: u64,
    pub play_non_idle_instructions: u64,
    pub dynamic_instructions: u64,
    pub idle_instructions: u64,
    pub non_idle_instructions: u64,
    pub play_native_share: f64,
    pub non_idle_native_share: f64,
    pub native_by_origin: BTreeMap<String, u64>,
    pub hd_fields: u64,
    pub hd_sd_switches: u64,
    pub ws_fields: u64,
    pub refusal_reasons: BTreeMap<String, u64>,
    pub audio_enabled: bool,
    pub audio_stream_hz: Option<u32>,
    pub audio_callbacks: u64,
    pub audio_underrun_slots: u64,
    pub audio_underrun_ms: f64,
    pub audio_idle_silence_ms: f64,
    pub audio_active_underrun_slots: u64,
    pub audio_idle_underrun_slots: u64,
    pub audio_contention_slots: u64,
    pub audio_dropped_slots: u64,
    pub audio_unobserved_underrun_slots: u64,
    pub audio_observation_drops: u64,
    pub pin_hashes: BTreeMap<String, Option<String>>,
    pub hd_pin_hashes: BTreeMap<String, Option<String>>,
}

impl PlayReport {
    /// Atomically write the JSON report to `path`.
    pub fn write_json(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, &bytes)?;
        match std::fs::rename(&tmp, path) {
            Ok(()) => Ok(()),
            Err(err) => {
                // On Windows, `rename` fails if the destination already exists.
                let _ = std::fs::remove_file(path);
                if let Err(retry_err) = std::fs::rename(&tmp, path) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(if retry_err.kind() == io::ErrorKind::NotFound {
                        err
                    } else {
                        retry_err
                    });
                }
                Ok(())
            }
        }
    }
}

/// Refuse writing `--play-report` on top of `--rom` or `--play-script`.
pub fn validate_report_path_distinct(
    report: &Path,
    rom: Option<&Path>,
    script: &Path,
) -> io::Result<()> {
    let same = |a: &Path, b: &Path| {
        a == b
            || match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
                (Ok(ca), Ok(cb)) => ca == cb,
                _ => false,
            }
    };
    if same(report, script) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--play-report {} must not overwrite --play-script {}",
                report.display(),
                script.display()
            ),
        ));
    }
    if let Some(rom) = rom {
        if same(report, rom) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "--play-report {} must not overwrite --rom {}",
                    report.display(),
                    rom.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Active play-script session owned by `Shell` on the `fn64-emu` thread.
pub struct PlayScriptSession {
    script: PlayScript,
    report_path: Option<PathBuf>,
    target_fields: u64,
    play_start_field: u64,
    play_window_started: bool,
    paused_at_play_window_start: bool,
    play_window_start_canonical: u64,
    play_window_start_batched_idle: u64,
    pin_fields: BTreeSet<u64>,
    pad: Rc<Cell<ContInput>>,
    _override_guard: fn64_abi::ControllerReadOverride,
    fields_run: u64,
    epoch: Instant,
    emulation_ns: Vec<u64>,
    emulation_cpu_ns: Vec<u64>,
    completed_at_ns: Vec<u64>,
    visibility: VisibilityTracker,
    audio_tracker: AudioUnderrunTracker,
    unique_presents: u64,
    last_pixel_signature: Option<((u32, u32), u64)>,
    last_resident_signature: Option<(u32, u32, u32, u64)>,
    hd_fields: u64,
    last_submitted_hd: Option<bool>,
    hd_sd_switches: u64,
    ws_fields: u64,
    pin_hashes: BTreeMap<u64, Option<String>>,
    hd_pin_hashes: BTreeMap<u64, Option<String>>,
    gpu_backend: Option<String>,
    gpu_adapter: Option<String>,
}

impl PlayScriptSession {
    pub fn install(
        script: PlayScript,
        report_path: Option<PathBuf>,
        requested_fields: Option<u64>,
        requested_window_start: Option<u64>,
        extra_pin_fields: &[u64],
        audio_enabled: bool,
        audio_metrics: Option<Arc<AudioPlayMetrics>>,
    ) -> io::Result<Self> {
        let (target_fields, play_start_field, pin_fields) =
            script.resolve_run_plan(requested_fields, requested_window_start, extra_pin_fields)?;
        let initial_pad = script.input(0);
        let pad = Rc::new(Cell::new(initial_pad));
        let held = Rc::clone(&pad);
        let guard = fn64_abi::ControllerReadOverride::install([true, false, false, false], move |port| {
            if port.index() == 0 {
                held.get()
            } else {
                ContInput::default()
            }
        });
        let initial_health = fn64_abi::audio_stream_health();
        Ok(Self {
            script,
            report_path,
            target_fields,
            play_start_field,
            play_window_started: play_start_field <= 1,
            paused_at_play_window_start: false,
            play_window_start_canonical: 0,
            play_window_start_batched_idle: 0,
            pin_fields,
            pad,
            _override_guard: guard,
            fields_run: 0,
            epoch: Instant::now(),
            emulation_ns: Vec::with_capacity(target_fields as usize),
            emulation_cpu_ns: Vec::with_capacity(target_fields as usize),
            completed_at_ns: Vec::with_capacity(target_fields as usize),
            visibility: VisibilityTracker::default(),
            audio_tracker: AudioUnderrunTracker::new(audio_enabled, audio_metrics, initial_health),
            unique_presents: 0,
            last_pixel_signature: None,
            last_resident_signature: None,
            hd_fields: 0,
            last_submitted_hd: None,
            hd_sd_switches: 0,
            ws_fields: 0,
            pin_hashes: BTreeMap::new(),
            hd_pin_hashes: BTreeMap::new(),
            gpu_backend: None,
            gpu_adapter: None,
        })
    }

    pub fn target_fields(&self) -> u64 {
        self.target_fields
    }

    pub fn play_start_field(&self) -> u64 {
        self.play_start_field
    }

    pub fn fields_run(&self) -> u64 {
        self.fields_run
    }

    pub fn is_complete(&self) -> bool {
        self.fields_run >= self.target_fields
    }

    /// True right after field `play_start_field - 1` completes, so the outer
    /// `emulation_thread` can split `measure_cpu_run` at the exact play-window
    /// start boundary without per-field measurement overhead.
    pub fn should_pause_for_play_window_start(&self) -> bool {
        !self.play_window_started && self.fields_run + 1 == self.play_start_field
    }

    pub fn mark_play_window_pause(&mut self) {
        self.paused_at_play_window_start = true;
    }

    pub fn take_play_window_pause(&mut self) -> bool {
        std::mem::take(&mut self.paused_at_play_window_start)
    }

    pub fn begin_play_window(&mut self, canonical: u64, batched_idle: u64) {
        self.play_window_started = true;
        self.play_window_start_canonical = canonical;
        self.play_window_start_batched_idle = batched_idle;
    }

    pub fn play_window_start_counters(&self) -> (u64, u64) {
        (
            self.play_window_start_canonical,
            self.play_window_start_batched_idle,
        )
    }

    pub fn report_path(&self) -> Option<&Path> {
        self.report_path.as_deref()
    }

    /// Stage the scripted port-1 controller state for the upcoming zero-based VI field.
    pub fn prepare_next_field(&self) {
        self.pad.set(self.script.input(self.fields_run));
    }

    pub fn set_gpu_info(&mut self, backend: String, adapter: Option<String>) {
        self.gpu_backend = Some(backend);
        self.gpu_adapter = adapter;
    }

    pub fn observe_ui(
        &mut self,
        window_open: bool,
        occluded: bool,
        minimized: bool,
        focused: bool,
        epoch: u64,
    ) {
        self.visibility
            .observe_ui(window_open, occluded, minimized, focused, epoch);
    }

    /// Account for one game-surface presentation actually acknowledged by the
    /// window (`PresentResult::Submitted` with no covering overlay).
    pub fn note_submitted_present(&mut self, picture: Option<&PreparedPlayPicture>) {
        self.visibility.note_submitted_present();
        let Some(pic) = picture else {
            return;
        };
        let is_new_picture = if let Some(sig) = pic.native_signature {
            if self.last_pixel_signature != Some(sig) {
                self.last_pixel_signature = Some(sig);
                true
            } else {
                false
            }
        } else if let Some(sig) = pic.resident_signature {
            if self.last_resident_signature != Some(sig) {
                self.last_resident_signature = Some(sig);
                true
            } else {
                false
            }
        } else {
            false
        };
        if is_new_picture {
            self.unique_presents += 1;
        }
        if pic.is_hd {
            self.hd_fields += 1;
        }
        if self
            .last_submitted_hd
            .replace(pic.is_hd)
            .is_some_and(|was| was != pic.is_hd)
        {
            self.hd_sd_switches += 1;
        }
        if pic.is_widescreen {
            self.ws_fields += 1;
        }
        for pin in &pic.pins {
            self.pin_hashes
                .insert(pin.field_number, pin.native_hash.clone());
            self.hd_pin_hashes
                .insert(pin.field_number, pin.hd_hash.clone());
        }
    }

    /// 1-based field number of the field that just completed (`fields_run`).
    pub fn current_field_number(&self) -> u64 {
        self.fields_run
    }

    pub fn wants_pin_hash(&self, field_number: u64) -> bool {
        self.pin_fields.contains(&field_number)
    }

    /// Record completion of one VI field pump.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_field(
        &mut self,
        emulation_dur: Duration,
        cpu_dur: Option<Duration>,
        completed_at: Instant,
        window_open: bool,
        occluded: bool,
        minimized: bool,
        focused: bool,
        occlusion_epoch: u64,
        audio_health: Option<fn64_audio::AudioStreamHealth>,
        audio_stream_hz: Option<u32>,
        audio_observations: &[fn64_audio::AudioUnderrunObservation],
        audio_dropped_observations: u64,
        ai_busy: bool,
    ) {
        self.fields_run += 1;
        let emu_ns = u64::try_from(emulation_dur.as_nanos()).unwrap_or(u64::MAX);
        self.emulation_ns.push(emu_ns);
        if let Some(cpu) = cpu_dur {
            self.emulation_cpu_ns
                .push(u64::try_from(cpu.as_nanos()).unwrap_or(u64::MAX));
        }
        let rel_ns = u64::try_from(completed_at.saturating_duration_since(self.epoch).as_nanos())
            .unwrap_or(u64::MAX);
        self.completed_at_ns.push(rel_ns);
        self.visibility
            .observe_field(window_open, occluded, minimized, focused, occlusion_epoch);
        self.audio_tracker.observe_field(
            audio_health,
            audio_observations,
            audio_dropped_observations,
            ai_busy,
        );
        if self.fields_run >= self.target_fields {
            self.audio_tracker
                .seal_at_final_field(audio_health, audio_stream_hz);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_report(
        &self,
        outcome: &str,
        rom_sha256: &str,
        active_renderer: &str,
        engine_mode: &str,
        execution_lane: &str,
        scale: u32,
        msaa: &str,
        widescreen: &str,
        texture_pack_active: bool,
        texture_pack_overrides: u64,
        native_share: NativeShareSummary,
        refusal_reasons: BTreeMap<String, u64>,
        final_audio_health: Option<fn64_audio::AudioStreamHealth>,
        audio_stream_hz: Option<u32>,
    ) -> PlayReport {
        let build = BuildIdentity::current();
        let emulation_ms = summarize_emulation_ns(&self.emulation_ns);
        let emulation_cpu_ms = (!self.emulation_cpu_ns.is_empty())
            .then(|| summarize_emulation_ns(&self.emulation_cpu_ns));
        let wall_ms = summarize_wall_timestamps(&self.completed_at_ns, &self.emulation_ns);
        let audio = self
            .audio_tracker
            .finalize(final_audio_health, audio_stream_hz);
        let mut pin_hashes = BTreeMap::new();
        let mut hd_pin_hashes = BTreeMap::new();
        for &field in &self.pin_fields {
            let key = field.to_string();
            pin_hashes.insert(key.clone(), self.pin_hashes.get(&field).cloned().flatten());
            hd_pin_hashes.insert(key, self.hd_pin_hashes.get(&field).cloned().flatten());
        }
        PlayReport {
            schema: PLAY_REPORT_SCHEMA_V1.to_owned(),
            outcome: outcome.to_owned(),
            engine_sha: build.engine_sha,
            dirty: build.dirty,
            build_stamped: build.build_stamped,
            platform: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            gpu_backend: self
                .gpu_backend
                .clone()
                .unwrap_or_else(|| active_renderer.to_owned()),
            gpu_adapter: self.gpu_adapter.clone(),
            active_renderer: active_renderer.to_owned(),
            engine_mode: engine_mode.to_owned(),
            execution_lane: execution_lane.to_owned(),
            rom_sha256: rom_sha256.to_owned(),
            play_script_sha256: self.script.sha256().to_owned(),
            input_provenance: self.script.provenance().to_owned(),
            scale,
            msaa: msaa.to_owned(),
            widescreen: widescreen.to_owned(),
            texture_pack_active,
            texture_pack_overrides,
            target_fields: self.target_fields,
            play_start_field: native_share.play_start_field,
            play_end_field: native_share.play_end_field,
            fields_run: self.fields_run,
            unique_presents: self.unique_presents,
            submitted_presents: self.visibility.submitted_presents(),
            window_visible_all_seconds: self.visibility.window_visible_all_seconds(),
            occluded_fields: self.visibility.occluded_fields(),
            occlusion_transitions: self.visibility.occlusion_transitions(),
            unfocused_fields: self.visibility.unfocused_fields(),
            focus_loss_transitions: self.visibility.focus_loss_transitions(),
            emulation_ms,
            emulation_cpu_ms,
            wall_ms,
            canonical_instructions: native_share.canonical_instructions,
            batched_idle_instructions: native_share.batched_idle_instructions,
            native_instructions: native_share.native_instructions,
            play_native_instructions: native_share.play_native_instructions,
            play_non_idle_instructions: native_share.play_non_idle_instructions,
            dynamic_instructions: native_share.dynamic_instructions,
            idle_instructions: native_share.idle_instructions,
            non_idle_instructions: native_share.non_idle_instructions,
            play_native_share: native_share.play_native_share,
            non_idle_native_share: native_share.non_idle_native_share,
            native_by_origin: native_share.native_by_origin,
            hd_fields: self.hd_fields,
            hd_sd_switches: self.hd_sd_switches,
            ws_fields: self.ws_fields,
            refusal_reasons,
            audio_enabled: audio.audio_enabled,
            audio_stream_hz: audio.audio_stream_hz,
            audio_callbacks: audio.audio_callbacks,
            audio_underrun_slots: audio.audio_underrun_slots,
            audio_underrun_ms: audio.audio_underrun_ms,
            audio_idle_silence_ms: audio.audio_idle_silence_ms,
            audio_active_underrun_slots: audio.audio_active_underrun_slots,
            audio_idle_underrun_slots: audio.audio_idle_underrun_slots,
            audio_contention_slots: audio.audio_contention_slots,
            audio_dropped_slots: audio.audio_dropped_slots,
            audio_unobserved_underrun_slots: audio.audio_unobserved_underrun_slots,
            audio_observation_drops: audio.audio_observation_drops,
            pin_hashes,
            hd_pin_hashes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_audio::{
        AudioStreamHealth, AudioUnderrunObservation, AudioUnderrunReason, HostExecutionPhase,
        HostSampleSlotCount,
    };

    fn valid_stamp(file_sha: &str) -> serde_json::Value {
        serde_json::json!({
            "protocol": fn64_runtime::multiplayer::wire::SIMULATION_PROTOCOL_VERSION,
            "timing_revision": TIMING_REVISION,
            "policy_digest": "b".repeat(64),
            "raw_file_key": &file_sha[..12],
        })
    }

    #[test]
    fn loads_bare_array_stamped_pads_and_holds_scripts() {
        let file_sha = "a".repeat(64);
        // 1. Bare array (`k10-probe` / `stage-d` format)
        let bare = PlayScript::parse_bytes(b"[[0,0,0],[32768,20,-10],[4096,-5,127]]", Some(&file_sha))
            .expect("bare pad array");
        assert_eq!(bare.fields(), 3);
        assert_eq!(bare.provenance(), "unstamped diagnostic input");
        assert_eq!(
            bare.input(1),
            ContInput {
                button: 32768,
                stick_x: 20,
                stick_y: -10
            }
        );
        assert_eq!(bare.input(99), ContInput::default());

        // 2. Stamped object (`FieldScript` format + optional pin_fields)
        let stamped_json = serde_json::json!({
            "timing_stamp": valid_stamp(&file_sha),
            "pads": [[0, 0, 0], [32768, 20, -10]],
            "pin_fields": [1, 2],
        })
        .to_string();
        let stamped = PlayScript::parse_bytes(stamped_json.as_bytes(), Some(&file_sha))
            .expect("stamped pads script");
        assert_eq!(stamped.fields(), 2);
        assert_eq!(stamped.provenance(), "stamped script");
        assert_eq!(stamped.pin_fields(), &BTreeSet::from([1, 2]));
        assert!(stamped.timing_stamp().is_some());

        // 3. Compact holds object
        let holds_json = serde_json::json!({
            "fields": 5,
            "holds": [
                {"from": 1, "to": 3, "buttons": 0x8000, "stick": [12, -34]},
                {"from": 4, "to": 5, "buttons": 0x1000, "stick": [0, 0]}
            ],
            "pin_fields": [3, 5]
        })
        .to_string();
        let holds =
            PlayScript::parse_bytes(holds_json.as_bytes(), Some(&file_sha)).expect("holds script");
        assert_eq!(holds.fields(), 5);
        assert_eq!(holds.provenance(), "unstamped holds script");
        assert_eq!(holds.input(0), ContInput::default());
        assert_eq!(
            holds.input(1),
            ContInput {
                button: 0x8000,
                stick_x: 12,
                stick_y: -34
            }
        );
        assert_eq!(holds.input(2), holds.input(1));
        assert_eq!(holds.input(3), ContInput::default());
        assert_eq!(holds.input(4).button, 0x1000);
    }

    #[test]
    fn rejects_invalid_or_mismatched_play_scripts_loudly() {
        let file_sha = "a".repeat(64);
        let wrong_sha = "c".repeat(64);
        for bad in [
            "[]".to_owned(),
            "[[65536,0,0]]".to_owned(),
            "[[0,-129,0]]".to_owned(),
            r#"{"pads":[[0,0,0]]}"#.to_owned(),
            r#"{"fields":0,"holds":[]}"#.to_owned(),
            r#"{"fields":4,"holds":[{"from":2,"to":2,"buttons":1,"stick":[0,0]}]}"#.to_owned(),
            r#"{"fields":4,"holds":[{"from":5,"to":6,"buttons":1,"stick":[0,0]}]}"#.to_owned(),
            serde_json::json!({
                "timing_stamp": valid_stamp(&wrong_sha),
                "pads": [[0, 0, 0]],
            })
            .to_string(),
            serde_json::json!({
                "timing_stamp": {
                    "protocol": 65535,
                    "timing_revision": TIMING_REVISION,
                    "policy_digest": "b".repeat(64),
                    "raw_file_key": &file_sha[..12],
                },
                "pads": [[0, 0, 0]],
            })
            .to_string(),
            serde_json::json!({
                "timing_stamp": valid_stamp(&file_sha),
                "pads": [[0, 0, 0]],
                "pin_fields": [2],
            })
            .to_string(),
        ] {
            assert!(
                PlayScript::parse_bytes(bad.as_bytes(), Some(&file_sha)).is_err(),
                "must reject {bad}"
            );
        }

        let script = PlayScript::parse_bytes(b"[[0,0,0],[1,0,0]]", None).unwrap();
        assert!(script.resolve_run_plan(Some(0), None, &[]).is_err());
        assert!(script.resolve_run_plan(Some(3), None, &[]).is_err());
        assert!(script.resolve_run_plan(Some(2), Some(0), &[]).is_err());
        assert!(script.resolve_run_plan(Some(2), Some(3), &[]).is_err());
        assert!(script.resolve_run_plan(Some(2), None, &[0]).is_err());
        assert!(script.resolve_run_plan(Some(2), None, &[3]).is_err());
        let (fields, play_start, pins) = script.resolve_run_plan(Some(2), None, &[2, 1, 2]).unwrap();
        assert_eq!(fields, 2);
        assert_eq!(play_start, 1);
        assert_eq!(pins, BTreeSet::from([1, 2]));
        let (fields_w, play_start_w, _) =
            script.resolve_run_plan(Some(2), Some(2), &[1, 2]).unwrap();
        assert_eq!(fields_w, 2);
        assert_eq!(play_start_w, 2);
    }

    #[test]
    fn timing_stats_and_worst_second_fps_catch_stalls() {
        // 180 fields at steady 60 Hz (16.666_667 ms each).
        let step_ns = 16_666_667u64;
        let steady: Vec<u64> = (0..180).map(|i| i * step_ns).collect();
        let fps = compute_worst_second_fps(&steady);
        assert!((fps - 60.0).abs() < 0.05, "steady 60 Hz fps={fps}");

        // Plant a 500 ms stall between field 60 and field 61.
        let mut stalled = steady.clone();
        for t in &mut stalled[61..] {
            *t += 500_000_000;
        }
        let stalled_fps = compute_worst_second_fps(&stalled);
        assert!(
            (stalled_fps - 30.0).abs() < 1.0,
            "500 ms stall should drop worst_second_fps to ~30, got {stalled_fps}"
        );

        let emu = summarize_emulation_ns(&[1_000_000, 2_000_000, 3_000_000, 4_000_000, 10_000_000]);
        assert_eq!(emu.p50, 3.0);
        assert_eq!(emu.max, 10.0);
        assert_eq!(emu.mean, 4.0);
    }

    #[test]
    fn audio_tracker_separates_idle_ai_gaps_from_active_audio_glitches() {
        let metrics = Arc::new(AudioPlayMetrics::default());
        metrics.on_create(32_000, 2);
        let mut tracker = AudioUnderrunTracker::new(
            true,
            Some(Arc::clone(&metrics)),
            Some(AudioStreamHealth::default()),
        );
        let now = Instant::now();
        let obs = |reason, missing: u64| AudioUnderrunObservation {
            sequence: 1,
            callback_at: now,
            reason,
            requested_sample_slots: HostSampleSlotCount::new(512),
            delivered_sample_slots: HostSampleSlotCount::new(512 - missing),
            ring_sample_slots_before: Some(HostSampleSlotCount::new(512 - missing)),
            phase: HostExecutionPhase::GuestStep,
        };

        // 1. Pre-activation / pure AI-idle gap: queue 16_000 frames (500 ms at 32 kHz)
        //    and simulate 64 slots of ring-empty silence before AI activates.
        metrics.on_idle_silence(16_000);
        let h1 = AudioStreamHealth {
            callbacks: 10,
            underrun_sample_slots: HostSampleSlotCount::new(64),
            ..Default::default()
        };
        tracker.observe_field(Some(h1), &[obs(AudioUnderrunReason::RingEmpty, 64)], 0, false);

        // 2. Guest activates AI DMA and streams active audio, then suffers a
        //    real 128-slot RingShort glitch and a 32-slot ProducerContention glitch.
        metrics.on_dma_started();
        let h2 = AudioStreamHealth {
            callbacks: 30,
            underrun_sample_slots: HostSampleSlotCount::new(64 + 128 + 32),
            contention_sample_slots: HostSampleSlotCount::new(32),
            ..Default::default()
        };
        tracker.observe_field(
            Some(h2),
            &[
                obs(AudioUnderrunReason::RingShort, 128),
                obs(AudioUnderrunReason::ProducerContention, 32),
            ],
            0,
            true,
        );

        // 3. Scene transition: AI goes idle again (no active DMA, AI not busy),
        //    queues 8_000 frames (250 ms at 32 kHz) of idle silence cleanly with 0 underruns.
        metrics.on_idle_silence(8_000);
        let h3 = AudioStreamHealth {
            callbacks: 50,
            underrun_sample_slots: HostSampleSlotCount::new(224),
            contention_sample_slots: HostSampleSlotCount::new(32),
            ..Default::default()
        };
        tracker.observe_field(Some(h3), &[], 0, false);

        // 4. Even during an idle field, ProducerContention is ALWAYS an active glitch!
        let h4 = AudioStreamHealth {
            callbacks: 60,
            underrun_sample_slots: HostSampleSlotCount::new(240),
            contention_sample_slots: HostSampleSlotCount::new(48),
            ..Default::default()
        };
        tracker.observe_field(
            Some(h4),
            &[obs(AudioUnderrunReason::ProducerContention, 16)],
            0,
            false,
        );

        let summary = tracker.finalize(Some(h4), Some(48_000));
        assert_eq!(summary.audio_underrun_slots, 240);
        assert_eq!(summary.audio_idle_underrun_slots, 64);
        assert_eq!(summary.audio_active_underrun_slots, 128 + 32 + 16);
        assert_eq!(
            summary.audio_active_underrun_slots + summary.audio_idle_underrun_slots,
            summary.audio_underrun_slots
        );
        assert!((summary.audio_idle_silence_ms - 750.0).abs() < 0.01);
        // 240 interleaved stereo slots at 48 kHz = 120 frames = 2.5 ms.
        assert!((summary.audio_underrun_ms - 2.5).abs() < 0.01);
        assert_eq!(summary.audio_contention_slots, 48);
        assert_eq!(summary.audio_unobserved_underrun_slots, 0);
        assert_eq!(summary.audio_observation_drops, 0);
    }

    #[test]
    fn audio_tracker_reconciles_unobserved_contention_and_isolates_post_run_drain() {
        let metrics = Arc::new(AudioPlayMetrics::default());
        metrics.on_create(32_000, 2);
        let mut tracker = AudioUnderrunTracker::new(
            true,
            Some(Arc::clone(&metrics)),
            Some(AudioStreamHealth::default()),
        );

        // During a pure-idle AI field, 40 slots of underrun occur with NO
        // observation records delivered (2 dropped): 24 are cumulative
        // contention slots and 16 are unexplained unobserved slots. NEITHER
        // may be hidden inside idle_underrun_slots!
        metrics.on_idle_silence(3_200);
        let h1 = AudioStreamHealth {
            callbacks: 12,
            underrun_sample_slots: HostSampleSlotCount::new(40),
            contention_sample_slots: HostSampleSlotCount::new(24),
            ..Default::default()
        };
        tracker.observe_field(Some(h1), &[], 2, false);

        // Seal strictly at the final completed field BEFORE the 250 ms
        // presentation drain window begins.
        tracker.seal_at_final_field(Some(h1), Some(48_000));

        // Simulate 512 slots of shutdown-drain underrun occurring AFTER seal.
        let post_drain_health = AudioStreamHealth {
            callbacks: 30,
            underrun_sample_slots: HostSampleSlotCount::new(40 + 512),
            contention_sample_slots: HostSampleSlotCount::new(24),
            ..Default::default()
        };
        // Late observe_field calls after seal are ignored too.
        tracker.observe_field(Some(post_drain_health), &[], 0, false);

        let summary = tracker.finalize(Some(post_drain_health), Some(48_000));
        assert_eq!(summary.audio_callbacks, 12);
        assert_eq!(summary.audio_underrun_slots, 40);
        assert_eq!(summary.audio_active_underrun_slots, 40);
        assert_eq!(summary.audio_idle_underrun_slots, 0);
        assert_eq!(summary.audio_contention_slots, 24);
        assert_eq!(summary.audio_unobserved_underrun_slots, 16);
        assert_eq!(summary.audio_observation_drops, 2);
    }

    #[test]
    fn visibility_tracker_flags_occluded_minimized_unfocused_and_headless_runs() {
        // Healthy visible & focused run
        let mut ok = VisibilityTracker::default();
        ok.observe_ui(true, false, false, true, 0);
        ok.observe_field(true, false, false, true, 0);
        ok.observe_field(true, false, false, true, 0);
        ok.note_submitted_present();
        assert!(ok.window_visible_all_seconds());
        assert_eq!(ok.occluded_fields(), 0);
        assert_eq!(ok.unfocused_fields(), 0);
        assert_eq!(ok.focus_loss_transitions(), 0);

        // Background focus loss without occlusion or resize -> permanently latched false!
        let mut unfocused = ok.clone();
        unfocused.observe_ui(true, false, false, false, 0);
        unfocused.observe_ui(true, false, false, true, 0);
        assert!(!unfocused.window_visible_all_seconds());
        assert_eq!(unfocused.occluded_fields(), 0);
        assert_eq!(unfocused.occlusion_transitions(), 0);
        assert_eq!(unfocused.focus_loss_transitions(), 1);

        // Field pumped while unfocused -> increments unfocused_fields too.
        let mut unfocused_field = ok.clone();
        unfocused_field.observe_field(true, false, false, false, 0);
        assert!(!unfocused_field.window_visible_all_seconds());
        assert_eq!(unfocused_field.unfocused_fields(), 1);
        assert_eq!(unfocused_field.focus_loss_transitions(), 1);

        // Occluded mid-run even briefly -> permanently flagged false
        let mut mid = ok.clone();
        mid.observe_ui(true, true, false, true, 1);
        mid.observe_ui(true, false, false, true, 2);
        assert!(!mid.window_visible_all_seconds());
        assert_eq!(mid.occlusion_transitions(), 2);

        // Minimized on Windows (`minimized = true`) -> flagged false
        let mut min = VisibilityTracker::default();
        min.observe_ui(true, false, false, true, 0);
        min.note_submitted_present();
        min.observe_field(true, false, true, true, 0);
        assert!(!min.window_visible_all_seconds());
        assert_eq!(min.occluded_fields(), 1);

        // Headless / zero submitted presents -> flagged false
        let mut headless = VisibilityTracker::default();
        headless.observe_ui(false, false, false, false, 0);
        headless.observe_field(false, false, false, false, 0);
        assert!(!headless.window_visible_all_seconds());
    }

    #[test]
    fn native_share_never_classifies_stepped_words_as_idle_and_isolates_play_window() {
        // B2 proof 1: 800 native + 100 dynamic block + 100 individually stepped words
        // with 0 batched idle = 1000 canonical, 0 idle -> exact 80.0% (NOT 88.89%!).
        let mut by_origin = BTreeMap::new();
        by_origin.insert("proven_resident".to_owned(), 800);
        let stepped = compute_windowed_native_shares(1, 60, 1000, 0, 0, 0, 800, 800, by_origin);
        assert_eq!(stepped.canonical_instructions, 1000);
        assert_eq!(stepped.batched_idle_instructions, 0);
        assert_eq!(stepped.non_idle_instructions, 1000);
        assert_eq!(stepped.dynamic_instructions, 200);
        assert!((stepped.non_idle_native_share - 0.80).abs() < 1e-6);
        assert!((stepped.play_native_share - 0.80).abs() < 1e-6);

        // B2 proof 2: Pre-window boot (fields 1..59) runs mostly dynamic/idle:
        //   pre-window: 500 canonical, 100 batched idle => 400 non-idle, 100 native (25%)
        //   play window (60..180): +1200 canonical, +200 batched idle => +1000 non-idle, +900 native (90%)
        //   full run: 1700 canonical, 300 batched idle => 1400 non-idle, 1000 native (71.4286%)
        let windowed = compute_windowed_native_shares(
            60,
            180,
            1700,
            300,
            500,
            100,
            1000,
            900,
            BTreeMap::new(),
        );
        assert_eq!(windowed.play_start_field, 60);
        assert_eq!(windowed.play_end_field, 180);
        assert_eq!(windowed.play_native_instructions, 900);
        assert_eq!(windowed.play_non_idle_instructions, 1000);
        assert!((windowed.play_native_share - 0.90).abs() < 1e-6);
        assert!((windowed.non_idle_native_share - (1000.0 / 1400.0)).abs() < 1e-5);
    }

    #[test]
    fn post_submit_picture_accounting_bounds_unique_presents_and_captures_hd_pins() {
        let script = PlayScript::parse_bytes(b"[[0,0,0],[1,0,0],[2,0,0]]", None).unwrap();
        let mut session =
            PlayScriptSession::install(script, None, Some(3), Some(1), &[1, 3], false, None)
                .unwrap();

        let pic_a = PreparedPlayPicture {
            native_signature: Some(((320, 240), 0xaaaa)),
            resident_signature: None,
            is_hd: true,
            is_widescreen: true,
            staged_native: Some(StagedPinImage::PreHashed("000000000000aaaa".to_owned())),
            staged_hd: Some(StagedPinImage::PreHashed("444444444444aaaa".to_owned())),
            pins: vec![PinnedPictureHash {
                field_number: 1,
                native_hash: Some("000000000000aaaa".to_owned()),
                hd_hash: Some("444444444444aaaa".to_owned()),
            }],
        };
        // Field 2 is dropped before submit (never reaches note_submitted_present).
        // Field 3 adopts pic_a via Stage::Keep carry, adding field 3's pin on the
        // same visual pixels, so unique_presents must stay 1 while both pins land!
        let mut pic_keep = PreparedPlayPicture {
            native_signature: None,
            resident_signature: None,
            is_hd: false,
            is_widescreen: false,
            staged_native: None,
            staged_hd: None,
            pins: vec![PinnedPictureHash {
                field_number: 3,
                native_hash: Some("000000000000bbbb".to_owned()),
                hd_hash: Some("444444444444bbbb".to_owned()),
            }],
        };
        pic_keep.carry_stage_from(&pic_a);

        // Submit only once (simulating field 1 replaced by Stage::Keep field 3).
        session.note_submitted_present(Some(&pic_keep));
        assert_eq!(session.visibility.submitted_presents(), 1);
        assert_eq!(session.unique_presents, 1);
        assert!(session.unique_presents <= session.visibility.submitted_presents());
        assert_eq!(session.hd_fields, 1);
        assert_eq!(session.ws_fields, 1);
        assert_eq!(session.hd_sd_switches, 0);
        assert_eq!(
            session.pin_hashes.get(&1).and_then(|v| v.as_deref()),
            Some("000000000000aaaa")
        );
        assert_eq!(
            session.pin_hashes.get(&3).and_then(|v| v.as_deref()),
            Some("000000000000aaaa"),
            "Stage::Keep carry must bind pin 3 to older displayed picture A, never incoming B"
        );
        assert_eq!(
            session.hd_pin_hashes.get(&1).and_then(|v| v.as_deref()),
            Some("444444444444aaaa")
        );
        assert_eq!(
            session.hd_pin_hashes.get(&3).and_then(|v| v.as_deref()),
            Some("444444444444aaaa")
        );
    }

    #[test]
    fn held_frame_pin_hashes_retained_picture_a_not_incoming_picture_b() {
        #[derive(Debug)]
        struct FakeResident(Vec<u8>);
        impl fn64_render::ResidentPresentationImage for FakeResident {
            fn read_rgba8(&self) -> Result<Vec<u8>, fn64_render::RenderError> {
                Ok(self.0.clone())
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let picture_a = vec![0xaa; 2 * 2 * 4];
        let picture_b = vec![0xbb; 2 * 2 * 4];
        let hd_a = vec![0xcc; 4 * 4 * 4];
        let expected_a = hash_rgba8(2, 2, &picture_a);
        let expected_b = hash_rgba8(2, 2, &picture_b);
        let expected_hd_a = hash_rgba8(4, 4, &hd_a);
        assert_ne!(expected_a, expected_b);

        // Case 1: Native RGBA picture A staged on field 1; on field 2 (pin),
        // incoming buffer holds picture B while selection returns Hold/Keep.
        let mut staged = StagedPlayPicture::default();
        let staged_f1 = staged.stage_native_rgba(2, 2, &picture_a, 1, false, false);
        let _incoming_unused = &picture_b;
        let held_f2 = staged.hold_staged(2, true, false, false);
        assert_eq!(held_f2.native_signature, staged_f1.native_signature);
        assert_eq!(held_f2.pins.len(), 1);
        assert_eq!(held_f2.pins[0].field_number, 2);
        assert_eq!(held_f2.pins[0].native_hash.as_deref(), Some(expected_a.as_str()));
        assert_ne!(held_f2.pins[0].native_hash.as_deref(), Some(expected_b.as_str()));
        assert_eq!(held_f2.pins[0].hd_hash, None);

        // Case 2: Resident GPU post-VI field A (with 2x resident HD A) staged
        // without readback on non-pin field 1; held on pin field 2 must read
        // back picture A (both 1x and HD), never incoming picture B.
        let mut words = [0u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        words[0] = 2;
        words[1] = 0x0010_0000;
        words[2] = 2;
        words[9] = 2;
        words[10] = 4;
        let pres = fn64_render::ViPresentation {
            noise_seed: 10,
            scanout: fn64_render::ViScanoutState::Registers(
                fn64_render::ViScanoutRegisters::from_words(words),
            ),
            ..Default::default()
        };
        let mut field_a = fn64_render::PresentedPostViField::resident(
            pres,
            2,
            2,
            Arc::new(FakeResident(picture_a.clone())),
        )
        .unwrap();
        let geom_a = fn64_render::PresentationGeometry::resident(
            0x0010_0000,
            2,
            4,
            4,
            Arc::new(FakeResident(hd_a.clone())),
        )
        .unwrap();
        field_a.set_presentation_geometry(Ok(geom_a));

        let mut staged_gpu = StagedPlayPicture::default();
        let staged_gpu_f1 = staged_gpu.stage_post_vi_field(&field_a, 1, 1, false, true, true);
        // Non-pin resident staging performed no pixel signature readback yet.
        assert!(staged_gpu_f1.native_signature.is_none());
        assert!(staged_gpu_f1.resident_signature.is_some());

        let held_gpu_f2 = staged_gpu.hold_staged(2, true, true, true);
        assert_eq!(held_gpu_f2.pins.len(), 1);
        assert_eq!(
            held_gpu_f2.pins[0].native_hash.as_deref(),
            Some(expected_a.as_str())
        );
        assert_ne!(
            held_gpu_f2.pins[0].native_hash.as_deref(),
            Some(expected_b.as_str())
        );
        assert_eq!(
            held_gpu_f2.pins[0].hd_hash.as_deref(),
            Some(expected_hd_a.as_str())
        );
    }

    #[test]
    fn play_report_round_trips_all_required_json_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        let mut refusal_reasons = BTreeMap::new();
        refusal_reasons.insert("timed-out".to_owned(), 2);
        let mut pin_hashes = BTreeMap::new();
        pin_hashes.insert("60".to_owned(), Some("0123456789abcdef".to_owned()));
        let mut hd_pin_hashes = BTreeMap::new();
        hd_pin_hashes.insert("60".to_owned(), Some("fedcba9876543210".to_owned()));
        let report = PlayReport {
            schema: PLAY_REPORT_SCHEMA_V1.to_owned(),
            outcome: "completed".to_owned(),
            engine_sha: "a".repeat(40),
            dirty: false,
            build_stamped: true,
            platform: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            gpu_backend: "metal".to_owned(),
            gpu_adapter: Some("Test GPU".to_owned()),
            active_renderer: "wgpu".to_owned(),
            engine_mode: "native".to_owned(),
            execution_lane: "native-overlays".to_owned(),
            rom_sha256: "b".repeat(64),
            play_script_sha256: "c".repeat(64),
            input_provenance: "stamped script".to_owned(),
            scale: 4,
            msaa: "4x".to_owned(),
            widescreen: "16:9".to_owned(),
            texture_pack_active: false,
            texture_pack_overrides: 0,
            target_fields: 120,
            play_start_field: 60,
            play_end_field: 120,
            fields_run: 120,
            unique_presents: 60,
            submitted_presents: 120,
            window_visible_all_seconds: true,
            occluded_fields: 0,
            occlusion_transitions: 0,
            unfocused_fields: 0,
            focus_loss_transitions: 0,
            emulation_ms: EmulationTimingStats {
                p50: 3.1,
                p95: 4.5,
                max: 6.2,
                mean: 3.3,
            },
            emulation_cpu_ms: Some(EmulationTimingStats {
                p50: 2.9,
                p95: 4.1,
                max: 5.5,
                mean: 3.0,
            }),
            wall_ms: WallTimingStats {
                p50: 16.67,
                p95: 16.9,
                max: 17.5,
                worst_second_fps: 59.9,
            },
            canonical_instructions: 1000,
            batched_idle_instructions: 50,
            native_instructions: 900,
            play_native_instructions: 540,
            play_non_idle_instructions: 560,
            dynamic_instructions: 50,
            idle_instructions: 50,
            non_idle_instructions: 950,
            play_native_share: 0.964286,
            non_idle_native_share: 0.947368,
            native_by_origin: BTreeMap::new(),
            hd_fields: 118,
            hd_sd_switches: 1,
            ws_fields: 118,
            refusal_reasons,
            audio_enabled: true,
            audio_stream_hz: Some(48_000),
            audio_callbacks: 100,
            audio_underrun_slots: 0,
            audio_underrun_ms: 0.0,
            audio_idle_silence_ms: 12.5,
            audio_active_underrun_slots: 0,
            audio_idle_underrun_slots: 0,
            audio_contention_slots: 0,
            audio_dropped_slots: 0,
            audio_unobserved_underrun_slots: 0,
            audio_observation_drops: 0,
            pin_hashes,
            hd_pin_hashes,
        };
        report.write_json(&path).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for key in [
            "engine_sha",
            "dirty",
            "platform",
            "gpu_backend",
            "engine_mode",
            "scale",
            "msaa",
            "widescreen",
            "texture_pack_active",
            "texture_pack_overrides",
            "play_start_field",
            "play_end_field",
            "fields_run",
            "unique_presents",
            "submitted_presents",
            "window_visible_all_seconds",
            "unfocused_fields",
            "focus_loss_transitions",
            "emulation_ms",
            "emulation_cpu_ms",
            "wall_ms",
            "batched_idle_instructions",
            "native_instructions",
            "play_native_instructions",
            "play_non_idle_instructions",
            "play_native_share",
            "non_idle_native_share",
            "hd_fields",
            "hd_sd_switches",
            "ws_fields",
            "refusal_reasons",
            "audio_underrun_slots",
            "audio_underrun_ms",
            "audio_idle_silence_ms",
            "audio_active_underrun_slots",
            "audio_unobserved_underrun_slots",
            "audio_observation_drops",
            "pin_hashes",
            "hd_pin_hashes",
        ] {
            assert!(raw.get(key).is_some(), "missing required JSON key {key}");
        }
        let decoded: PlayReport = serde_json::from_value(raw).unwrap();
        assert_eq!(decoded, report);
    }

    #[test]
    fn build_identity_fails_closed_when_dirty_not_stamped() {
        let rev = "a".repeat(40);
        let clean_release_cache = BuildIdentity::from_revisions(Some(&rev), Some(&rev));
        assert!(!clean_release_cache.dirty && clean_release_cache.build_stamped);
        assert_eq!(clean_release_cache.engine_sha, rev);
        let dev_unstamped = BuildIdentity::from_revisions(None, Some(&rev));
        assert!(dev_unstamped.dirty && !dev_unstamped.build_stamped);
        assert_eq!(dev_unstamped.engine_sha, rev);
        let unknown = BuildIdentity::from_revisions(None, None);
        assert!(unknown.dirty && !unknown.build_stamped);
        assert_eq!(unknown.engine_sha, "unstamped");
    }
}
