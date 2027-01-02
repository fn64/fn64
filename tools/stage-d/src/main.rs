//! Stage D probe: boot one ROM headlessly in emulated time, drive the
//! controller with the adaptive policy, and record per-field evidence (frame
//! hash, controller reads, delivered input, audio counters) for the offline
//! D1/D2 verdict in `stage_d.py`.
//!
//! `--mute-from-s S` keeps the driver's decisions but delivers a neutral pad
//! from that emulated second on. Because emulation and the driver are
//! deterministic, a muted run matches the driven run field for field until
//! then, so any later divergence is caused by input. `--mute-from-s 0` is the
//! no-input control.

#[allow(dead_code)]
#[path = "../../corpus-reel/src/boot.rs"]
mod boot;
#[allow(dead_code)]
#[path = "../../corpus-reel/src/capture.rs"]
mod capture;
mod accessory;
mod driver;
mod field_scripts;
mod live;
mod power_on;
mod rcp_trace;
mod save_manifest;
mod saves;
#[cfg(test)]
mod synthetic;
#[cfg(test)]
mod synthetic_pages;

use fn64_boot_harness::save_file;
use driver::{Driver, FieldObservation, PadState, Policy, Reason};
use fn64_boot_harness::field_replay::TimingStamp;
use power_on::{Held, PowerOn};
use serde::Serialize;
use std::cell::Cell;
use std::io::Write as _;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

const DEVICE_ADVANCES_PER_PUMP: u32 = 4096;
const SCHEMA: &str = "fn64.stage-d.run.v1";
/// A run with `--diag-clock-shift`. No scorer knows it, so none can take such a record for a result.
const SHIFTED_SCHEMA: &str = "fn64.stage-d.clock-shifted-run.v1";
/// A run with `--diag-unchecked-stamp`. No scorer knows it either.
const UNCHECKED_SCHEMA: &str = "fn64.stage-d.unchecked-stamp-run.v1";

#[cfg(unix)]
fn thread_cpu_secs() -> Option<f64> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid out-pointer for the duration of the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    (rc == 0).then_some(ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9)
}

#[cfg(not(unix))]
fn thread_cpu_secs() -> Option<f64> {
    None
}

/// Emulation runs on one thread, so its CPU time measures emulated progress
/// independent of host load; wall time is the fallback without that clock.
struct Budget {
    wall_start: Instant,
    cpu_start: Option<f64>,
}

impl Budget {
    fn new() -> Self {
        Self { wall_start: Instant::now(), cpu_start: thread_cpu_secs() }
    }

    fn used_secs(&self) -> f64 {
        match (self.cpu_start, thread_cpu_secs()) {
            (Some(start), Some(now)) => now - start,
            _ => self.wall_start.elapsed().as_secs_f64(),
        }
    }

    fn kind(&self) -> &'static str {
        if self.cpu_start.is_some() { "thread_cpu" } else { "wall" }
    }
}

/// Whether to attach a blank in-memory Controller Pak when the booted ROM has no cart save chip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DefaultPak {
    #[default]
    None,
    NoSave,
}

#[derive(Clone)]
struct Args {
    rom: PathBuf,
    out_dir: PathBuf,
    fields: u64,
    /// The generic player's policy; `None` exactly when `field_scripts` is given.
    policy: Option<PathBuf>,
    /// Play the fixed script this table binds to the ROM instead of the generic player.
    field_scripts: Option<PathBuf>,
    mute_from: Option<u64>,
    save_type: Option<fn64_runtime::SaveType>,
    /// Declared cartridge hardware; excludes `save_type`.
    save_manifest: Option<PathBuf>,
    timeout_secs: u64,
    snap_every_fields: u64,
    ffmpeg: Option<PathBuf>,
    /// Frame hashes of an earlier run; stop after the first field that differs.
    stop_on_divergence_from: Option<Vec<String>>,
    device_trace: bool,
    rcp_trace: Option<rcp_trace::Window>,
    diag_census: bool,
    audio_stages: bool,
    /// The shell's save directory layout; `None` keeps the cartridge save in memory.
    save_dir: Option<PathBuf>,
    controller_pak: bool,
    default_pak: DefaultPak,
    save_chips: Option<PathBuf>,
    /// Diagnostic: start CP0 Count this many ticks late. Such a run is never scored.
    diag_clock_shift: Option<u32>,
    /// Diagnostic: play a script whose timing stamp is missing or another build's. Never scored.
    diag_unchecked_stamp: bool,
    /// Lab: a screen reader's socket, asked for the pad while it plays a recipe. Never scored.
    pad_from: Option<PathBuf>,
    /// With `pad_from`: what the save devices hold, in the form of a script table's `start`.
    start: Option<PathBuf>,
}

const USAGE: &str = "usage: fn64-stage-d --rom <path> --out-dir <dir> (--policy <policy.toml> | --field-scripts <table.json>) \
[--seconds S] [--mute-from-s S] [--timeout-secs N] [--save-type sram|eeprom4k|eeprom16k|flash | --save-manifest <manifest.json>] \
[--snap-every-s S --ffmpeg <path>] [--stop-on-divergence-from <run.json>] [--device-trace] [--rcp-trace FIRST:END[:HEX_START:HEX_END]] [--diag-census] [--audio-stages] \
[--save-dir <dir> [--controller-pak] | --save-chips <table.json> | --default-pak none|no-save] [--diag-clock-shift TICKS] [--diag-unchecked-stamp] [--pad-from <socket> --start <start.json>]";

impl Args {
    /// The schema of every record this process writes, whatever ends the run.
    fn schema(&self) -> &'static str {
        if self.pad_from.is_some() {
            return live::SCHEMA;
        }
        match (self.diag_unchecked_stamp, self.diag_clock_shift) {
            (true, _) => UNCHECKED_SCHEMA,
            (false, Some(_)) => SHIFTED_SCHEMA,
            (false, None) => SCHEMA,
        }
    }
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Args {
    let mut rom = None;
    let mut out_dir = None;
    let mut policy = None;
    let mut field_scripts = None;
    let mut seconds = 180.0f64;
    let mut mute_from_s: Option<f64> = None;
    let mut save_type = None;
    let mut save_manifest = None;
    let mut timeout_secs = 900u64;
    let mut snap_every_s = 0.0f64;
    let mut ffmpeg = None;
    let mut stop_on_divergence_from = None;
    let mut device_trace = false;
    let mut rcp_trace = None;
    let mut diag_census = false;
    let mut audio_stages = false;
    let mut save_dir = None;
    let mut controller_pak = false;
    let mut default_pak: Option<DefaultPak> = None;
    let mut save_chips = None;
    let mut diag_clock_shift = None;
    let mut diag_unchecked_stamp = false;
    let mut pad_from = None;
    let mut start = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().unwrap_or_else(|| panic!("{name} needs a value\n{USAGE}"));
        match arg.as_str() {
            "--rom" => rom = Some(PathBuf::from(value("--rom"))),
            "--out-dir" => out_dir = Some(PathBuf::from(value("--out-dir"))),
            "--policy" => policy = Some(PathBuf::from(value("--policy"))),
            "--field-scripts" => {
                let path = PathBuf::from(value("--field-scripts"));
                assert!(field_scripts.replace(path).is_none(), "--field-scripts given twice");
            }
            "--seconds" => seconds = value("--seconds").parse().expect("--seconds number"),
            "--mute-from-s" => mute_from_s = Some(value("--mute-from-s").parse().expect("--mute-from-s number")),
            "--timeout-secs" => timeout_secs = value("--timeout-secs").parse().expect("--timeout-secs integer"),
            "--snap-every-s" => snap_every_s = value("--snap-every-s").parse().expect("--snap-every-s number"),
            "--ffmpeg" => ffmpeg = Some(PathBuf::from(value("--ffmpeg"))),
            "--rcp-trace" => {
                assert!(rcp_trace.is_none(), "duplicate --rcp-trace");
                rcp_trace = Some(rcp_trace::Window::parse(&value("--rcp-trace")).expect("invalid --rcp-trace range"));
            }
            "--device-trace" => device_trace = true,
            "--diag-census" => diag_census = true,
            "--audio-stages" => audio_stages = true,
            "--save-dir" => save_dir = Some(PathBuf::from(value("--save-dir"))),
            "--controller-pak" => controller_pak = true,
            "--default-pak" => {
                let mode = match value("--default-pak").as_str() {
                    "none" => DefaultPak::None,
                    "no-save" => DefaultPak::NoSave,
                    other => panic!("unknown --default-pak {other}"),
                };
                assert!(default_pak.replace(mode).is_none(), "--default-pak given twice");
            }
            "--save-chips" => {
                let path = PathBuf::from(value("--save-chips"));
                assert!(save_chips.replace(path).is_none(), "--save-chips given twice");
            }
            "--diag-clock-shift" => {
                let ticks: u32 = value("--diag-clock-shift").parse().expect("--diag-clock-shift integer");
                assert!(ticks != 0, "--diag-clock-shift 0 is an ordinary run; leave it out");
                assert!(diag_clock_shift.replace(ticks).is_none(), "--diag-clock-shift given twice");
            }
            "--diag-unchecked-stamp" => diag_unchecked_stamp = true,
            "--pad-from" => pad_from = Some(PathBuf::from(value("--pad-from"))),
            "--start" => start = Some(PathBuf::from(value("--start"))),
            "--stop-on-divergence-from" => {
                let path = value("--stop-on-divergence-from");
                let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
                let run: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"));
                assert!(run["schema"] == SCHEMA, "{path} is not a {SCHEMA} record, so no run stops where it differs");
                let frames = run["trace"]["frame"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{path} has no trace.frame array"))
                    .iter()
                    .map(|v| v.as_str().unwrap_or_else(|| panic!("{path}: non-string frame hash")).to_string())
                    .collect();
                stop_on_divergence_from = Some(frames);
            }
            "--save-manifest" => {
                let path = PathBuf::from(value("--save-manifest"));
                assert!(save_manifest.replace(path).is_none(), "--save-manifest given twice");
            }
            "--save-type" => {
                save_type = Some(match value("--save-type").as_str() {
                    "sram" => fn64_runtime::SaveType::SramBanked,
                    "eeprom4k" => fn64_runtime::SaveType::Eeprom4k,
                    "eeprom16k" => fn64_runtime::SaveType::Eeprom16k,
                    "flash" => fn64_runtime::SaveType::FlashRam,
                    other => panic!("unknown --save-type {other}"),
                })
            }
            other => panic!("unknown argument {other}\n{USAGE}"),
        }
    }
    assert!(
        save_manifest.is_none() || save_type.is_none(),
        "--save-manifest and --save-type both choose the cartridge save; give one"
    );
    let to_fields = |s: f64| {
        assert!(s.is_finite() && s >= 0.0, "time {s} must be finite and not negative");
        (s * driver::FIELDS_PER_SECOND as f64).round() as u64
    };
    let snap_every_fields = to_fields(snap_every_s);
    assert!(
        snap_every_fields == 0 || ffmpeg.is_some(),
        "--snap-every-s needs --ffmpeg (snapshots are encoded as PNG)"
    );
    assert!(save_chips.is_none() || save_dir.is_none(), "--save-chips requires fresh in-memory saves");
    assert!(!controller_pak || save_dir.is_some(), "--controller-pak needs --save-dir");
    let default_pak = default_pak.unwrap_or(DefaultPak::None);
    if default_pak != DefaultPak::None {
        assert!(
            save_dir.is_none() && save_chips.is_none() && !controller_pak,
            "--default-pak no-save requires fresh in-memory saves without --save-dir, --controller-pak or --save-chips"
        );
    }
    if field_scripts.is_some() {
        assert!(policy.is_none(), "--field-scripts replaces the generic player; do not give --policy");
        assert!(
            save_dir.is_none() && save_chips.is_none() && save_manifest.is_none() && default_pak == DefaultPak::None,
            "--field-scripts takes no --save-dir, --save-chips, --save-manifest or --default-pak"
        );
        assert!(save_type.is_none(), "--field-scripts takes no --save-type; the table's start names it");
    } else {
        assert!(policy.is_some(), "{USAGE}");
        assert!(!diag_unchecked_stamp, "--diag-unchecked-stamp needs --field-scripts");
    }
    assert!(pad_from.is_some() == start.is_some(), "--pad-from and --start need each other");
    if pad_from.is_some() {
        assert!(ffmpeg.is_some(), "--pad-from needs --ffmpeg (the pictures are encoded as PNG)");
        assert!(
            field_scripts.is_none() && save_type.is_none() && save_manifest.is_none() && save_dir.is_none()
                && save_chips.is_none() && default_pak == DefaultPak::None && mute_from_s.is_none()
                && stop_on_divergence_from.is_none(),
            "--pad-from takes no other player, save setup, mute or reference"
        );
    }
    Args {
        rom: rom.unwrap_or_else(|| panic!("{USAGE}")),
        out_dir: out_dir.unwrap_or_else(|| panic!("{USAGE}")),
        policy,
        field_scripts,
        fields: to_fields(seconds),
        mute_from: mute_from_s.map(to_fields),
        save_type,
        save_manifest,
        timeout_secs,
        snap_every_fields,
        ffmpeg,
        stop_on_divergence_from,
        device_trace,
        rcp_trace,
        diag_census,
        audio_stages,
        save_dir,
        controller_pak,
        default_pak,
        save_chips,
        diag_clock_shift,
        diag_unchecked_stamp,
        pad_from,
        start,
    }
}

/// `--diag-clock-shift` as this ROM gets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct ClockShift {
    ticks: u32,
    /// CP0 Count at game entry, in place of the default.
    entry_count: u32,
}

impl ClockShift {
    fn of(rom: &std::path::Path, ticks: u32) -> Self {
        let raw = std::fs::read(rom).expect("read rom");
        let rom = fn64_discover_core::rom::normalize(&raw).expect("--diag-clock-shift: not a ROM");
        Self::after(fn64_session::default_entry_count(&rom.bytes), ticks)
    }

    fn after(default: u32, ticks: u32) -> Self {
        Self { ticks, entry_count: default.wrapping_add(ticks) }
    }
}

/// Neither part is what a scorer pins, so none that checks the policy takes the record.
fn mark((policy, sha256): (String, String), mark: String) -> (String, String) {
    (format!("{policy}+{mark}"), format!("{mark}:{sha256}"))
}

#[derive(Clone, Serialize)]
struct CrashInfo {
    location: String,
    message: String,
    /// Field in progress when the panic fired; per-field arrays end before it.
    field: Option<u64>,
}

#[derive(Serialize)]
struct HoldRecord {
    from: u64,
    to: u64,
    buttons: u16,
    stick: [i8; 2],
    reason: Reason,
    /// Standard-controller reads on port 1 that returned this hold's pad.
    reads: u32,
}

#[derive(Serialize)]
struct ShortBoundary {
    gfx_tasks: u64,
    hold_reads: Option<u32>,
}

/// Per-field evidence, appended at each field boundary. A panic hook must not
/// call back into the ABI, so everything it writes lives here.
#[derive(Default, Serialize)]
struct Trace {
    /// fnv1a-64 of the latest presented field (RGBA + dims) at the end of
    /// each VI field, hex; "" before the first present.
    frame: Vec<String>,
    /// Bit 0: the presented frame changed this field. Bit 1: the latest
    /// present is non-black and non-uniform.
    flags: Vec<u8>,
    /// Port-1 standard-controller reads during each field.
    polls: Vec<u16>,
    holds: Vec<HoldRecord>,
    /// Cumulative AI buffers and nonzero PCM samples, sampled once per second.
    ai_buffers: Vec<u64>,
    audio_nonzero: Vec<u64>,
    /// `[field, hz]` each time the AI DAC rate the guest programmed (`fn64_abi::ai_rate_hz`)
    /// changed, observed at the end of that field; 0 Hz means no rate is programmed.
    ai_rate_changes: Vec<(u64, u32)>,
    /// Cumulative SI DMAs started (all PIF traffic, not only pad reads),
    /// sampled once per second: the guest's side of the polling cadence.
    si_dma: Vec<u64>,
    /// Cumulative PI DMAs started, sampled once per second: distinguishes
    /// heavy cartridge loading pauses from true polling hangs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pi_dma: Vec<u64>,
    gfx_tasks: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    at_1500: Option<ShortBoundary>,
    snaps: Vec<u64>,
}

/// `--save-dir` evidence. Everything here is readable from the panic hook (atomics and plain files).
struct SaveState {
    save_type: String,
    cart: Option<PathBuf>,
    cart_written_at_start: bool,
    counts: Arc<saves::SaveCounts>,
    pak: Option<PakState>,
    exit_flush: Option<String>,
}

struct PakState {
    path: PathBuf,
    existed_at_start: bool,
    written_at_start: bool,
    flush_error: Option<String>,
}

#[derive(Serialize)]
struct SaveRecord {
    save_type: String,
    /// The cartridge file held more than the erased fill (`0xFF`) before boot / when run.json was written.
    written_at_start: bool,
    written_at_end: Option<bool>,
    /// Device reads and writes that reached the file.
    reads: u64,
    writes: u64,
    /// "ok"; the shell's reason it did not persist ("not written because the guest crashed: ..",
    /// "cartridge: ..", "Controller Pak: .."); or "skipped: the run panicked" (the panic hook exits
    /// before any flush). None while the run is in progress.
    exit_flush: Option<String>,
    pak: Option<PakRecord>,
}

#[derive(Serialize)]
struct PakRecord {
    existed_at_start: bool,
    /// The image differs from a freshly formatted pak.
    written_at_start: bool,
    written_at_end: Option<bool>,
    /// The first failed once-per-second flush.
    flush_error: Option<String>,
}

fn written(held: std::io::Result<Held>) -> Option<bool> {
    held.ok().map(|held| held != Held::Blank)
}

impl SaveState {
    fn record(&self, crashed: bool) -> SaveRecord {
        SaveRecord {
            save_type: self.save_type.clone(),
            written_at_start: self.cart_written_at_start,
            written_at_end: self.cart.as_deref().and_then(|path| written(saves::cart_held(path))),
            reads: self.counts.reads.load(Ordering::Relaxed),
            writes: self.counts.writes.load(Ordering::Relaxed),
            exit_flush: if crashed { Some("skipped: the run panicked".to_string()) } else { self.exit_flush.clone() },
            pak: self.pak.as_ref().map(|p| PakRecord {
                existed_at_start: p.existed_at_start,
                written_at_start: p.written_at_start,
                written_at_end: written(saves::pak_held(&p.path)),
                flush_error: p.flush_error.clone(),
            }),
        }
    }
}

struct Run {
    started: Instant,
    cart_id: Option<String>,
    rom_sha256: Option<String>,
    trace: Trace,
    timed_out: bool,
    stopped_at_divergence: Option<u64>,
    /// The field at which the `--pad-from` reader ended the run.
    stopped_by_reader: Option<u64>,
    /// `FN64_EXC_STORM_CUTOFF` ended the run.
    exception_storm: bool,
    cap_kind: &'static str,
    emulation_secs: f64,
    save: Option<SaveState>,
    save_binding: Option<save_manifest::SaveBinding>,
    accessory: Option<accessory::Binding>,
    field_script: Option<field_scripts::Binding>,
    final_state: Option<FinalState>,
    clock_shift: Option<ClockShift>,
    power_on: Option<PowerOn>,
    timing_stamp: Option<TimingStamp>,
    /// `--audio-stages`: one cumulative row per completed 60-field bucket.
    audio_stages: Option<Vec<Vec<u64>>>,
}

/// What a scripted run left behind, so two replays can be compared past the last frame.
#[derive(Serialize)]
struct FinalState {
    sim_time: u64,
    rdram_sha256: String,
}

impl FinalState {
    /// Reads only; call between pumps.
    fn read() -> Self {
        let mut rdram = Vec::new();
        fn64_abi::with_registered_physical_rdram_read(|live| live.copy_storage_range(0, live.len(), &mut rdram))
            .expect("the ABI owns guest RDRAM after boot");
        Self { sim_time: fn64_abi::sim_time(), rdram_sha256: save_manifest::sha256_hex(&rdram) }
    }
}

#[derive(Serialize)]
struct Record<'a> {
    schema: &'static str,
    cart_id: &'a Option<String>,
    rom_sha256: &'a Option<String>,
    policy: &'a str,
    policy_sha256: &'a str,
    target_fields: u64,
    vi_fields: u64,
    mute_from: Option<u64>,
    timed_out: bool,
    stopped_at_divergence: Option<u64>,
    /// Present only when `FN64_EXC_STORM_CUTOFF` ended the run; the storm
    /// itself is in `diag-census.json`.
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped_by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped_by_reader: Option<u64>,
    cap_kind: &'static str,
    cap_secs: u64,
    emulation_secs: f64,
    wall_secs: f64,
    crash: Option<CrashInfo>,
    /// The AI DAC rate programmed when the run ended, in Hz; None when none was.
    ai_rate_hz: Option<u32>,
    /// Present with `--save-dir`.
    save: Option<SaveRecord>,
    /// With `--save-type` only: the cartridge save forced on the ROM.
    #[serde(skip_serializing_if = "Option::is_none")]
    save_type_override: Option<String>,
    /// With `--save-manifest` only; without it the record has no such key.
    #[serde(skip_serializing_if = "Option::is_none")]
    save_binding: &'a Option<save_manifest::SaveBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accessory: &'a Option<accessory::Binding>,
    /// With `--field-scripts` only. `final_state` is there with `--pad-from` too.
    #[serde(skip_serializing_if = "Option::is_none")]
    field_script: &'a Option<field_scripts::Binding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    final_state: &'a Option<FinalState>,
    /// With `--diag-clock-shift` only, like the schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    diag_clock_shift: Option<ClockShift>,
    /// Like `timing_stamp`, absent only when the boot did not finish.
    #[serde(skip_serializing_if = "Option::is_none")]
    power_on: &'a Option<PowerOn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timing_stamp: &'a Option<TimingStamp>,
    trace: &'a Trace,
}

static CENSUS: OnceLock<fn64_diag::CensusFile> = OnceLock::new();
static ARGS: OnceLock<Args> = OnceLock::new();
static POLICY_ID: OnceLock<(String, String)> = OnceLock::new();
static RUN: Mutex<Option<Run>> = Mutex::new(None);
static CRASH_OWNER: AtomicBool = AtomicBool::new(false);

fn record<'a>(run: &'a Run, args: &Args, policy_id: &'a (String, String), crash: Option<CrashInfo>) -> Record<'a> {
    let (policy, policy_sha256) = policy_id;
    Record {
        schema: args.schema(),
        cart_id: &run.cart_id,
        rom_sha256: &run.rom_sha256,
        policy,
        policy_sha256,
        target_fields: args.fields,
        vi_fields: run.trace.frame.len() as u64,
        mute_from: args.mute_from,
        stopped_at_divergence: run.stopped_at_divergence,
        stopped_by: run.exception_storm.then_some(fn64_diag::exception::ExceptionStorm::TAG),
        stopped_by_reader: run.stopped_by_reader,
        timed_out: run.timed_out,
        cap_kind: run.cap_kind,
        cap_secs: args.timeout_secs,
        emulation_secs: run.emulation_secs,
        wall_secs: run.started.elapsed().as_secs_f64(),
        save: run.save.as_ref().map(|s| s.record(crash.is_some())),
        save_type_override: args.save_type.map(|save_type| format!("{save_type:?}")),
        save_binding: &run.save_binding,
        accessory: &run.accessory,
        field_script: &run.field_script,
        final_state: &run.final_state,
        diag_clock_shift: run.clock_shift,
        power_on: &run.power_on,
        timing_stamp: &run.timing_stamp,
        crash,
        ai_rate_hz: run.trace.ai_rate_changes.last().map(|&(_, hz)| hz).filter(|&hz| hz != 0),
        trace: &run.trace,
    }
}

/// Through a scratch file made here, never one that was there: that could be another name of a file
/// worth keeping.
fn replace_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::fs::File::create_new(&tmp)?.write_all(bytes)?;
    std::fs::rename(tmp, path)
}

fn write_record(run: &Run, args: &Args, crash: Option<CrashInfo>) -> std::io::Result<()> {
    let record = record(run, args, POLICY_ID.get().expect("policy id set before boot"), crash);
    replace_file(&args.out_dir.join("run.json"), &serde_json::to_vec(&record).map_err(std::io::Error::other)?)?;
    // Secondary evidence, like the census: a failed write never costs run.json.
    if let Some(rows) = &run.audio_stages {
        if let Err(e) = replace_file(&args.out_dir.join("audio-stages.json"), audio_stages_json(rows).to_string().as_bytes()) {
            let _ = writeln!(std::io::stderr(), "[stage-d] audio-stages.json write failed: {e}");
        }
    }
    Ok(())
}

/// Output-side counts that lead each `--audio-stages` row, before
/// [`fn64_abi::AudioStageCounts::COLUMNS`].
const AUDIO_OUTPUT_COLUMNS: [&str; 6] =
    ["ai_buffers", "backend_buffers", "samples", "nonzero_samples", "audio_tasks", "other_tasks"];

fn audio_stage_row(
    output: fn64_abi::AudioOutputStats,
    tasks: fn64_abi::RspTaskStarts,
    stages: fn64_abi::AudioStageCounts,
) -> Vec<u64> {
    let mut row = vec![
        output.ai_buffers,
        output.backend_buffers,
        output.samples,
        output.nonzero_samples,
        tasks.audio(),
        tasks.shim.other + tasks.raw_kick.other,
    ];
    row.extend(stages.row());
    row
}

/// Counts only: nothing here names the ROM, a path or an address.
fn audio_stages_json(rows: &[Vec<u64>]) -> serde_json::Value {
    let columns: Vec<_> =
        AUDIO_OUTPUT_COLUMNS.iter().chain(fn64_abi::AudioStageCounts::COLUMNS).collect();
    serde_json::json!({
        "schema": "fn64.stage-d.audio-stages.v1",
        "fields_per_row": driver::FIELDS_PER_SECOND,
        "columns": columns,
        "cumulative": rows,
    })
}

/// Same contract as corpus-reel's hook: finalize before unwinding (a second
/// panic in a destructor during unwind aborts with nothing written), and park
/// every later panicking thread so it cannot kill the first mid-write.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info.location().map_or_else(
            || "unknown".to_string(),
            |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
        );
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".to_string());
        let _ = writeln!(std::io::stderr(), "[stage-d] panic at {location}: {message}");
        let Some(args) = ARGS.get() else { return };
        if CRASH_OWNER.swap(true, Ordering::SeqCst) {
            loop {
                std::thread::park();
            }
        }
        if args.rcp_trace.is_some() {
            if let Err(error) = rcp_trace::flush() {
                let _ = writeln!(std::io::stderr(), "[stage-d] saving panic RCP history failed: {error}");
            }
        }
        if let Some(census) = CENSUS.get() {
            let file = info.location().map_or_else(String::new, |l| fn64_diag::normalize_location(l.file()));
            fn64_diag::hit_with(fn64_diag::Kind::Refusal, "panic", || {
                format!("{file}: {}", fn64_diag::normalize_message(&message))
            });
            fn64_diag::exception::finish_first_fault(fn64_diag::exception::HandlerOutcome::Panic);
            write_census(census);
        }
        let wrote = match RUN.try_lock() {
            Ok(slot) => slot.as_ref().map(|run| {
                let crash = CrashInfo {
                    location: location.clone(),
                    message: message.clone(),
                    field: Some(run.trace.frame.len() as u64),
                };
                write_record(run, args, Some(crash))
            }),
            Err(_) => None,
        };
        match wrote {
            Some(Ok(())) => std::process::exit(3),
            Some(Err(e)) => {
                let _ = writeln!(std::io::stderr(), "[stage-d] finalize after panic failed: {e}");
                std::process::exit(4)
            }
            None => {
                let minimal = serde_json::json!({
                    "schema": args.schema(),
                    "crash": {"location": location, "message": message, "field": null},
                });
                let _ = replace_file(&args.out_dir.join("run.json"), minimal.to_string().as_bytes());
                std::process::exit(3)
            }
        }
    }));
}

fn with_run<T>(f: impl FnOnce(&mut Run) -> T) -> T {
    let mut slot = RUN.lock().unwrap_or_else(|e| e.into_inner());
    f(slot.as_mut().expect("run state installed"))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Latest presented field, kept for hashing and snapshots.
#[derive(Default)]
struct Latest {
    hash: Option<u64>,
    lit: bool,
    visual: Option<driver::visual::FrameVisualSummary>,
    rgba: Vec<u8>,
    size: (usize, usize),
}

impl Latest {
    fn write_png(&self, args: &Args, path: &std::path::Path) -> std::io::Result<()> {
        let mut scaled = Vec::new();
        capture::scale_to_output(&self.rgba, self.size.0, self.size.1, &mut scaled);
        let ffmpeg = args.ffmpeg.as_ref().expect("checked in parse_args");
        capture::write_png(ffmpeg, &scaled, path)
    }

    /// Drain every delivery this field; returns whether the frame changed.
    fn drain(&mut self) -> bool {
        let mut changed = false;
        while let Some(delivery) = fn64_abi::take_presented_post_vi_field() {
            let fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. } = delivery else {
                continue;
            };
            let (w, h) = (field.width(), field.height());
            let rgba = field.rgba8();
            let hash = fnv1a_64(rgba) ^ (u64::from(w) << 32 | u64::from(h));
            if self.hash != Some(hash) {
                changed = true;
                self.hash = Some(hash);
                self.lit = !capture::is_uniform_rgba(rgba) && capture::is_non_black(rgba);
                self.visual = if self.lit {
                    driver::visual::extract(rgba, w as usize, h as usize)
                } else {
                    None
                };
                self.rgba.clear();
                self.rgba.extend_from_slice(rgba);
                self.size = (w as usize, h as usize);
            }
        }
        changed
    }
}

/// Per-emulated-second counts of the device events behind controller polling,
/// bucketed by VI interrupt ordinal. Diagnostic only (`--device-trace`): it
/// retains the whole device trace, so keep such runs short.
fn device_cadence(events: &[fn64_runtime::DeviceTraceEvent]) -> serde_json::Value {
    use fn64_runtime::{DeviceNotification as N, DeviceTraceKind as K, InterruptSource as I};
    let names = [
        "vi", "si_dma_started", "si_bytes_committed", "si_busy_cleared", "pif_control_started",
        "pif_control_complete", "mi_si_raised", "mi_si_cleared", "notify_si_dma_complete",
        "notify_pif_control_complete", "mi_vi_raised", "notify_vi_retrace",
        "si_dma_dram_to_pif", "si_dma_pif_to_dram", "si_dma_controller_hle",
    ];
    let mut per_second: Vec<[u64; 15]> = Vec::new();
    let mut vi = 0u64;
    for e in events {
        let slot = match e.kind {
            K::ViInterrupt => Some(0),
            K::SiDmaStarted(_) => Some(1),
            K::SiBytesCommitted(_) => Some(2),
            K::SiBusyCleared => Some(3),
            K::PifControlStarted(_) => Some(4),
            K::PifControlComplete(_) => Some(5),
            K::MiInterruptRaised(I::Si) => Some(6),
            K::MiInterruptCleared(I::Si) => Some(7),
            K::NotificationReady(N::SiDmaComplete(_)) => Some(8),
            K::NotificationReady(N::PifControlComplete { .. }) => Some(9),
            K::MiInterruptRaised(I::Vi) => Some(10),
            K::NotificationReady(N::ViRetrace { .. }) => Some(11),
            _ => None,
        };
        let second = (vi / driver::FIELDS_PER_SECOND) as usize;
        if per_second.len() <= second {
            per_second.resize(second + 1, [0; 15]);
        }
        if let Some(i) = slot {
            per_second[second][i] += 1;
        }
        if let K::SiDmaStarted(req) = e.kind {
            let dir = match req.kind {
                fn64_runtime::SiDmaKind::DramToPif => 12,
                fn64_runtime::SiDmaKind::PifToDram => 13,
                fn64_runtime::SiDmaKind::ControllerQuery | fn64_runtime::SiDmaKind::ControllerRead => 14,
            };
            per_second[second][dir] += 1;
        }
        if matches!(e.kind, K::ViInterrupt) {
            vi += 1;
        }
    }
    serde_json::json!({
        "schema": "fn64.stage-d.device-cadence.v1",
        "columns": names,
        "per_second": per_second,
    })
}

/// Cumulative per-thread resume/yield counts, when the executor yield census
/// is armed (`FN64_EXECUTOR_YIELD_CENSUS=1` at boot).
fn census_sample() -> Option<serde_json::Value> {
    let fn64_runtime::ExecutorYieldCensusSnapshot::Armed(report) = fn64_abi::executor_yield_census_snapshot()
    else {
        return None;
    };
    Some(serde_json::Value::Object(
        report
            .threads
            .iter()
            .map(|t| {
                (
                    format!("{:?}", t.thread),
                    serde_json::json!({"resumes": t.resumes.to_vec(), "yields": t.yields.to_vec()}),
                )
            })
            .collect(),
    ))
}

/// Who holds the pad.
enum Input {
    Explore(Box<Driver>),
    Script(field_scripts::Player),
    Live(Box<live::Live>),
}

impl Input {
    fn pad_for(&mut self, field: u64) -> (PadState, Option<driver::Hold>) {
        match self {
            Self::Explore(driver) => driver.pad_for(field),
            Self::Script(player) => player.pad_for(field),
            // Its holds end when the next look says so; `extend_hold` records them as they go.
            Self::Live(live) => (live.pad_for(field), None),
        }
    }

    fn observe(&mut self, field: u64, observation: FieldObservation) {
        match self {
            Self::Explore(driver) => driver.observe(field, observation),
            Self::Live(live) => live.driver().observe(field, observation),
            Self::Script(_) => {}
        }
    }
}

impl Trace {
    /// Record that `pad` was held from `field` for `delta` fields more; returns its hold.
    fn extend_hold(&mut self, field: u64, delta: u64, pad: PadState, reason: Reason) -> usize {
        let stick = [pad.stick_x, pad.stick_y];
        match self.holds.last_mut() {
            Some(h) if (h.to, h.buttons, h.stick, h.reason) == (field, pad.buttons, stick, reason) => h.to += delta,
            _ => self.holds.push(HoldRecord { from: field, to: field + delta, buttons: pad.buttons, stick, reason, reads: 0 }),
        }
        self.holds.len() - 1
    }
}

/// The picture a reader last saw, and what happened since.
#[derive(Default)]
struct SinceLook {
    picture: Option<(u64, PathBuf)>,
    changes: u64,
    reads: u64,
    nonzero_samples: u64,
}

impl SinceLook {
    /// Write the latest picture unless it is the last one still, and ask the reader about it.
    fn ask(&mut self, live: &mut live::Live, rom: &str, field: u64, latest: &Latest, args: &Args) -> Result<bool, live::Failure> {
        if let Some(hash) = latest.hash.filter(|&hash| self.picture.as_ref().is_none_or(|(last, _)| *last != hash)) {
            let path = args.out_dir.join(format!("look-{field:05}.png"));
            latest.write_png(args, &path).map_err(|e| live::Failure::Picture(e.kind()))?;
            self.picture = Some((hash, path));
        }
        let nonzero_samples = fn64_abi::audio_output_stats().nonzero_samples;
        let look = live::Look {
            rom,
            field,
            picture: self.picture.as_ref().map(|(_, path)| path.as_path()),
            changes: self.changes,
            reads: self.reads,
            sound: nonzero_samples > self.nonzero_samples,
        };
        let goes_on = live.ask(&look)?;
        *self = Self { picture: self.picture.take(), nonzero_samples, ..Self::default() };
        Ok(goes_on)
    }
}

/// End a run that did not get its input: a script not played, or a reader that did not answer. The
/// record has no trace, so nothing can score it, and no crash, so nothing can count it against the
/// game.
fn stop_for_harness_failure(args: &Args, failure: &dyn std::fmt::Display) -> ! {
    // The panic hook writes the same file; whoever claims this first is the only writer.
    if CRASH_OWNER.swap(true, Ordering::SeqCst) {
        loop {
            std::thread::park();
        }
    }
    eprintln!("[stage-d] harness failure: {failure}");
    let record = with_run(|run| {
        serde_json::json!({
            "schema": args.schema(),
            "rom_sha256": run.rom_sha256,
            "crash": null,
            "harness_failure": failure.to_string(),
            "field_script": run.field_script,
            "power_on": run.power_on,
            "timing_stamp": run.timing_stamp,
        })
    });
    let wrote = replace_file(&args.out_dir.join("run.json"), record.to_string().as_bytes());
    // Not a panic: its hook would park this thread. `stage_d.py` makes the record from this line.
    if let Err(e) = wrote {
        eprintln!("[stage-d] harness failure: {failure}; run.json write failed: {e}");
    }
    std::process::exit(field_scripts::HARNESS_FAILURE_EXIT)
}

/// Before anything was played: there is no record to write.
fn refuse_script(why: &dyn std::fmt::Display) -> ! {
    refuse("field-scripts", why)
}

/// A reader is told where each picture is, so none may be there from another run; and they are the
/// game's, so only for their owner.
fn create_private(dir: &std::path::Path) -> std::io::Result<()> {
    let mut new = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut new, 0o700);
    new.create(dir)
}

fn refuse(option: &str, why: &dyn std::fmt::Display) -> ! {
    eprintln!("[stage-d] {option} refused: {why}");
    std::process::exit(field_scripts::HARNESS_FAILURE_EXIT)
}

fn main() {
    run(parse_args(std::env::args().skip(1)), |rom, options| boot::boot_rom(rom, options, None));
}

/// `boot` gets the ROM file's contents, whose digest is in the run's timing stamp.
fn run(args: Args, boot: impl FnOnce(Vec<u8>, boot::BootOptions) -> boot::BootInfo) {
    let script = args.field_scripts.as_deref().map(|table| {
        field_scripts::bind(table, &args.rom, &args.out_dir, args.fields, args.mute_from)
            .unwrap_or_else(|rejection| refuse_script(&rejection))
    });
    let bound = args.save_manifest.as_deref().map(|manifest| {
        save_manifest::bind(manifest, &args.rom, args.save_dir.as_deref()).unwrap_or_else(|rejection| {
            eprintln!("[stage-d] save-manifest rejected: {rejection}");
            std::process::exit(rejection.exit_code())
        })
    });
    let (save_binding, save_type) = match bound {
        Some((binding, declared)) => (Some(binding), declared),
        None => (None, args.save_type),
    };
    let (field_script, player, start) = match script {
        Some(script) => (Some(script.binding), Some(script.player), Some(script.start)),
        None => (None, None, args.start.as_deref().map(|path| {
            field_scripts::load_start(path, &args.rom, &args.out_dir).unwrap_or_else(|rejection| refuse("start", &rejection))
        })),
    };
    let save_type = start.as_ref().map_or_else(
        || boot::SaveTypeChoice::from_override(save_type),
        |start| start.save_type,
    );
    let clock_shift = args.diag_clock_shift.map(|ticks| ClockShift::of(&args.rom, ticks));
    if args.pad_from.is_some() {
        create_private(&args.out_dir).unwrap_or_else(|e| refuse("out-dir", &format_args!("no new folder there: {}", e.kind())));
    }
    std::fs::create_dir_all(&args.out_dir).expect("create out dir");
    let policy = args.policy.as_ref().map(|path| {
        let text = std::fs::read_to_string(path).expect("read policy");
        Policy::parse(&text).unwrap_or_else(|e| panic!("{e}"))
    });
    let chips = args.save_chips.as_ref().map(|path| {
        accessory::Table::parse(&std::fs::read(path).expect("read --save-chips"))
            .expect("invalid --save-chips")
    });
    // A scripted run names its script here, so nothing pinned to a policy accepts its record.
    let policy_id = match (&policy, &field_script) {
        (Some(policy), None) => (policy.name.clone(), policy.sha256_hex.clone()),
        (None, Some(script)) => ("field-script".to_string(), script.script_sha256().to_string()),
        _ => unreachable!("parse_args admits exactly one input source"),
    };
    let marks = [
        clock_shift.map(|shift| format!("clock-shift-{}", shift.ticks)),
        args.diag_unchecked_stamp.then(|| "unchecked-stamp".to_string()),
        args.pad_from.is_some().then(|| "recipe".to_string()),
    ];
    let policy_id = marks.into_iter().flatten().fold(policy_id, mark);
    POLICY_ID.set(policy_id).expect("policy id once");
    let mut start = start;
    let began = start.as_ref().map(|start| start.record.clone());
    let start_accessory = start.as_mut().and_then(|start| start.accessory.take());
    *RUN.lock().unwrap() = Some(Run {
        started: Instant::now(),
        cart_id: None,
        rom_sha256: None,
        trace: Trace::default(),
        timed_out: false,
        stopped_at_divergence: None,
        stopped_by_reader: None,
        exception_storm: false,
        cap_kind: "thread_cpu",
        emulation_secs: 0.0,
        save: None,
        save_binding: save_binding.clone(),
        accessory: None,
        field_script: field_script.clone(),
        final_state: None,
        clock_shift,
        power_on: None,
        timing_stamp: None,
        audio_stages: args.audio_stages.then(Vec::new),
    });
    ARGS.set(args.clone()).ok().expect("args set once");
    install_panic_hook();
    if args.diag_census {
        let census = fn64_diag::CensusFile::at_path(&args.out_dir.join("diag-census.json"));
        if CENSUS.set(census).is_err() {
            panic!("diag census opened twice");
        }
        fn64_diag::redact(&args.rom.to_string_lossy());
        fn64_diag::arm();
    }

    let audio = capture::AudioCapture::default();
    let counts = Arc::new(saves::SaveCounts::default());
    let cart_at_start = Rc::new(Cell::new(None));
    let save_storage = args.save_dir.clone().map(|dir| {
        let (counts, cart_at_start) = (counts.clone(), cart_at_start.clone());
        Box::new(move |ty: fn64_runtime::SaveType, sha: &str| {
            let path = save_file::save_path_for_sha(&dir, sha);
            let (cart, held) = saves::open_cart(&path, ty, counts)
                .unwrap_or_else(|e| panic!("--save-dir: {}: {e}", path.display()));
            cart_at_start.set(Some((path, held)));
            Box::new(cart) as Box<dyn fn64_runtime::SaveStorage>
        }) as boot::SaveOpener
    });
    let save_storage = match start {
        Some(start) => {
            Some(Box::new(move |ty: fn64_runtime::SaveType, _: &str| {
                Box::new(start.storage(ty)) as Box<dyn fn64_runtime::SaveStorage>
            }) as boot::SaveOpener)
        }
        None => save_storage,
    };
    let rom = std::fs::read(&args.rom).expect("read rom");
    let rom_file_sha256 = save_manifest::sha256_hex(&rom);
    let entry_count = clock_shift.map(|shift| shift.entry_count);
    let info = boot(
        rom,
        boot::BootOptions {
            save_type,
            audio: Some(audio.backend()),
            log_tag: "corpus-reel",
            wait_pc_telemetry: false,
            host_kernel: false,
            save_storage,
            diag_entry_count: entry_count,
            diag_ipl3_stage2: false,
            caches: fn64_runtime::CacheModel::Coherent,
        },
    );
    if let Some(binding) = &save_binding {
        binding.assert_booted(&info.rom_sha256_hex, &info.save_type);
    }
    if let Some(binding) = &field_script {
        if !binding.is_for(&info.rom_sha256_hex) {
            refuse_script(&"the ROM changed after its script was bound");
        }
    }
    let (save, accessory) = match began {
        Some(start) => (start.save, start.accessory),
        None => (Held::Blank, Held::None),
    };
    let mut power_on = PowerOn { save_type: info.save_type.clone(), save, accessory };
    if let Some(accessory) = start_accessory {
        accessory.plug_in();
    }
    if let Some(table) = chips {
        let binding = table.bind(&info.rom_sha256_hex, policy.as_ref().expect("checked in parse_args"));
        if binding.controller_pak {
            fn64_abi::attach_controller_pak(0, fn64_runtime::ControllerPak::new());
            power_on.accessory = Held::Blank;
        }
        with_run(|run| run.accessory = Some(binding));
    }
    let pak_file = args.controller_pak.then(|| {
        let dir = args.save_dir.as_ref().expect("checked in parse_args");
        std::fs::create_dir_all(dir).expect("create --save-dir");
        let (file, pak) = save_file::ControllerPakFile::open(dir, &info.rom_sha256_hex)
            .unwrap_or_else(|e| panic!("--controller-pak: {e}"));
        let existed = file.path().exists();
        power_on.accessory = saves::pak_image_held(pak.raw_image());
        fn64_abi::attach_controller_pak(0, pak);
        (file, existed)
    });
    if args.default_pak == DefaultPak::NoSave
        && info.save_type == "None"
        && power_on.accessory == Held::None
    {
        fn64_abi::attach_controller_pak(0, fn64_runtime::ControllerPak::new());
        power_on.accessory = Held::Blank;
    }
    let cart = cart_at_start.take().map(|(path, held)| {
        power_on.save = held;
        path
    });
    let stamp = |entry_count| power_on.stamp(&rom_file_sha256, info.host_kernel, entry_count);
    let timing_stamp = stamp(entry_count);
    if let Some(binding) = field_script.as_ref().filter(|_| !args.diag_unchecked_stamp) {
        // A clock shift is asked for on top of the script and has a schema of its own.
        if let Err(rejection) = binding.check_stamp(&stamp(None)) {
            refuse_script(&rejection);
        }
    }
    // Created only for an accepted boot, so a refused one can be retried in the same directory.
    if args.rcp_trace.is_some() {
        let kernel = fn64_abi::executor_control_evidence_snapshot().kernel_authority;
        rcp_trace::open(&args.out_dir, kernel).expect("open private RCP trace");
    }
    with_run(|run| {
        run.cart_id = Some(info.cart_id.clone());
        run.rom_sha256 = Some(info.rom_sha256_hex.clone());
        if args.save_dir.is_some() {
            run.save = Some(SaveState {
                save_type: info.save_type.clone(),
                cart,
                cart_written_at_start: power_on.save != Held::Blank,
                counts: counts.clone(),
                pak: pak_file.as_ref().map(|(file, existed)| PakState {
                    path: file.path().to_path_buf(),
                    existed_at_start: *existed,
                    written_at_start: power_on.accessory != Held::Blank,
                    flush_error: None,
                }),
                exit_flush: None,
            });
        }
        run.power_on = Some(power_on);
        run.timing_stamp = Some(timing_stamp);
    });
    // Dirty pak bytes reach the file once per emulated second, never after a guest crash.

    // Single-threaded `Rc` cells: the override callback runs inside device
    // execution on this thread and must not call back into the ABI.
    let pad_cell = Rc::new(Cell::new(PadState::NEUTRAL));
    let reads = Rc::new(Cell::new(0u32));
    let override_guard = {
        let (pad_cell, reads) = (pad_cell.clone(), reads.clone());
        fn64_abi::ControllerReadOverride::install([true, false, false, false], move |port| {
            if port.index() != 0 {
                return fn64_runtime::ContInput { button: 0, stick_x: 0, stick_y: 0 };
            }
            reads.set(reads.get().saturating_add(1));
            let pad = pad_cell.get();
            if fn64_runtime::rcp_trace::active() {
                fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Pad {
                    buttons: pad.buttons,
                    stick_x: pad.stick_x,
                    stick_y: pad.stick_y,
                });
            }
            fn64_runtime::ContInput { button: pad.buttons, stick_x: pad.stick_x, stick_y: pad.stick_y }
        })
    };

    if args.device_trace {
        fn64_abi::set_device_trace_enabled(true);
    }
    if args.audio_stages {
        fn64_abi::set_audio_stage_census_enabled(true);
    }
    let mut census: Vec<serde_json::Value> = Vec::new();

    let budget = Budget::new();
    let deadline = args.timeout_secs as f64;
    with_run(|run| run.cap_kind = budget.kind());
    let mut drain = fn64_boot_harness::GuestDrain::default();
    let mut input = match (policy, player) {
        (_, Some(player)) => Input::Script(player),
        (policy, None) => {
            let driver = Driver::new(policy.expect("checked in parse_args"));
            match &args.pad_from {
                Some(socket) => Input::Live(Box::new(
                    live::Live::connect(socket, driver).unwrap_or_else(|failure| stop_for_harness_failure(&args, &failure)),
                )),
                None => Input::Explore(Box::new(driver)),
            }
        }
    };
    let mut since_look = SinceLook::default();
    #[cfg(feature = "play-checks")]
    let mut checks = field_script.as_ref().map(|_| {
        let exe = std::env::current_exe().expect("running probe");
        let mut proof = std::fs::File::create_new(args.out_dir.join("play-probe.json")).expect("new probe identity");
        writeln!(proof, "{}", serde_json::json!({
            "engine_revision": option_env!("FN64_BUILD_SHA"),
            "probe_sha256": save_manifest::sha256_hex(&std::fs::read(exe).expect("read running probe")),
        })).expect("write probe identity");
        std::fs::File::create_new(args.out_dir.join("field-checks.jsonl")).expect("new check file")
    });
    let mut latest = Latest::default();
    let mut field = 0u64;
    let mut current_hold: Option<usize> = None;

    while field < args.fields {
        if budget.used_secs() >= deadline {
            with_run(|run| run.timed_out = true);
            break;
        }
        if let Some(window) = &args.rcp_trace {
            window.begin(field);
        }
        if let Input::Live(live) = &mut input {
            if live.looks_at(field) {
                let goes_on = since_look
                    .ask(live, &info.rom_sha256_hex, field, &latest, &args)
                    .unwrap_or_else(|failure| stop_for_harness_failure(&args, &failure));
                if !goes_on {
                    with_run(|run| run.stopped_by_reader = Some(field));
                    break;
                }
            }
        }
        let (decided, started) = input.pad_for(field);
        let muted = args.mute_from.is_some_and(|m| field >= m);
        let pad = if muted { PadState::NEUTRAL } else { decided };
        pad_cell.set(pad);
        if let Some(h) = started {
            with_run(|run| {
                run.trace.holds.push(HoldRecord {
                    from: h.from_field,
                    to: h.to_field,
                    buttons: h.pad.buttons,
                    stick: [h.pad.stick_x, h.pad.stick_y],
                    reason: h.reason,
                    reads: 0,
                });
                current_hold = Some(run.trace.holds.len() - 1);
            });
        }
        reads.set(0);

        let start_vi = fn64_abi::device_trace_summary().vi_interrupts;
        let mut device_advances = 0u32;
        let mut inner_steps = 0u32;
        let mut over_budget = false;
        loop {
            inner_steps = inner_steps.wrapping_add(1);
            if (inner_steps & 0x3ff) == 0 && budget.used_secs() >= deadline {
                over_budget = true;
                break;
            }
            if fn64_diag::exception::storm().is_some() {
                with_run(|run| run.exception_storm = true);
                break;
            }
            let next_priority = fn64_abi::next_runnable_priority();
            let guest_thread_started = fn64_abi::has_started_guest_thread();
            match drain.before_step(next_priority, guest_thread_started) {
                fn64_boot_harness::DrainDecision::Step => {
                    assert!(fn64_abi::run_one_step());
                    drain.record_step(next_priority.expect("runnable priority"), guest_thread_started);
                    if fn64_abi::device_trace_summary().vi_interrupts > start_vi {
                        break;
                    }
                }
                fn64_boot_harness::DrainDecision::AdvanceField => {
                    if fn64_abi::next_vi_deadline().is_some() {
                        let adv = drain.advance_to_next_device_event();
                        device_advances += 1;
                        if matches!(adv, fn64_boot_harness::DeviceAdvance::ViFields { .. })
                            || device_advances >= DEVICE_ADVANCES_PER_PUMP
                        {
                            break;
                        }
                    } else if let Some(target) = fn64_abi::next_device_deadline() {
                        let current = fn64_abi::sim_time();
                        fn64_abi::advance_virtual_time(target.max(current));
                        drain.begin_field();
                        device_advances += 1;
                        if device_advances >= DEVICE_ADVANCES_PER_PUMP {
                            break;
                        }
                    } else {
                        drain.begin_field();
                        break;
                    }
                }
            }
        }
        if args.rcp_trace.is_some() {
            rcp_trace::flush().expect("flush RCP history");
        }
        if over_budget {
            with_run(|run| run.timed_out = true);
            break;
        }
        if with_run(|run| run.exception_storm) {
            break;
        }
        // A pump that crossed several retraces is one observation spread over
        // `delta` fields: the reads and the new present land on the first.
        let delta = fn64_abi::device_trace_summary()
            .vi_interrupts
            .saturating_sub(start_vi)
            .max(1)
            .min(args.fields - field);
        match &input {
            Input::Script(player) => {
                if let Some(skipped) = player.skipped_input(field, delta) {
                    stop_for_harness_failure(&args, &skipped);
                }
            }
            Input::Live(live) => {
                live.passed(field, delta).unwrap_or_else(|failure| stop_for_harness_failure(&args, &failure));
            }
            Input::Explore(_) => {}
        }
        let field_reads = reads.get();
        let changed = latest.drain();
        #[cfg(feature = "play-checks")]
        if let Some(file) = &mut checks {
            writeln!(file, "{}", serde_json::json!({
                "field":field, "fields":delta, "vi_begin":start_vi,
                "vi_end":fn64_abi::device_trace_summary().vi_interrupts,
                "state": FinalState::read(),
            })).expect("write field check");
        }
        let (gfx_tasks, _) = fn64_abi::task_counts();
        let audio_stats = fn64_abi::audio_output_stats();
        let audio_stage_row = fn64_abi::audio_stage_counts()
            .map(|stages| audio_stage_row(audio_stats, fn64_abi::rsp_task_starts(), stages));
        let ai_rate_hz = fn64_abi::ai_rate_hz().unwrap_or(0);
        let trace_summary = fn64_abi::device_trace_summary();
        let si_dma = trace_summary.si_dma_started;
        let pi_dma = trace_summary.pi_dma_started;
        let snap = args.snap_every_fields > 0
            && (field / args.snap_every_fields) != ((field + delta) / args.snap_every_fields);
        with_run(|run| {
            run.emulation_secs = budget.used_secs();
            let audio_stages = &mut run.audio_stages;
            let t = &mut run.trace;
            t.gfx_tasks = gfx_tasks;
            if t.ai_rate_changes.last().map_or(0, |&(_, hz)| hz) != ai_rate_hz {
                t.ai_rate_changes.push((field, ai_rate_hz));
            }
            if let Input::Live(live) = &input {
                since_look.changes += u64::from(changed);
                since_look.reads += u64::from(field_reads);
                if pad != PadState::NEUTRAL {
                    current_hold = Some(t.extend_hold(field, delta, pad, live.reason()));
                }
            }
            if let Some(i) = current_hold {
                if pad != PadState::NEUTRAL {
                    t.holds[i].reads = t.holds[i].reads.saturating_add(field_reads);
                }
            }
            // A standalone short run truncates this same pump at field 1,500.
            // Past its CPU cap the screen must capture the short run separately.
            if field < 1500 && field + delta >= 1500 && run.emulation_secs < 900.0 {
                t.at_1500 = Some(ShortBoundary {
                    gfx_tasks,
                    hold_reads: current_hold.map(|i| t.holds[i].reads),
                });
            }
            let hash = latest.hash.map_or_else(String::new, |h| format!("{h:016x}"));
            for k in 0..delta {
                let f = field + k;
                t.frame.push(hash.clone());
                t.flags.push(u8::from(changed && k == 0) | (u8::from(latest.lit) << 1));
                t.polls.push(if k == 0 { u16::try_from(field_reads).unwrap_or(u16::MAX) } else { 0 });
                if (f + 1).is_multiple_of(driver::FIELDS_PER_SECOND) {
                    t.ai_buffers.push(audio_stats.ai_buffers);
                    t.audio_nonzero.push(audio_stats.nonzero_samples);
                    t.si_dma.push(si_dma);
                    t.pi_dma.push(pi_dma);
                    if let (Some(rows), Some(row)) = (audio_stages.as_mut(), &audio_stage_row) {
                        rows.push(row.clone());
                    }
                }
            }
        });
        for k in 0..delta {
            let second_end = (field + k + 1).is_multiple_of(driver::FIELDS_PER_SECOND);
            input.observe(
                field + k,
                FieldObservation {
                    polled: k == 0 && field_reads > 0,
                    frame_changed: k == 0 && changed,
                    lit_hash: latest.hash.filter(|_| latest.lit),
                    visual: latest.visual.filter(|_| latest.lit),
                    si_total: second_end.then_some(si_dma),
                    audible: second_end && audio_stats.nonzero_samples > 0,
                    audio_nonzero_total: second_end.then_some(audio_stats.nonzero_samples),
                    ai_buffers_total: second_end.then_some(audio_stats.ai_buffers),
                },
            );
        }
        let diverged = args.stop_on_divergence_from.as_ref().and_then(|reference| {
            let hash = latest.hash.map_or_else(String::new, |h| format!("{h:016x}"));
            (field..field + delta).find(|&f| reference.get(f as usize).is_some_and(|r| *r != hash))
        });
        if args.device_trace && (field / 60) != ((field + delta) / 60) {
            census.extend(census_sample());
        }
        let second_ended = (field / driver::FIELDS_PER_SECOND) != ((field + delta) / driver::FIELDS_PER_SECOND);
        field += delta;
        if let Some((file, _)) = pak_file.as_ref().filter(|_| second_ended && fn64_abi::session_crash().is_none()) {
            if let Err(e) = file.flush_port_one() {
                with_run(|run| {
                    run.save.as_mut().and_then(|s| s.pak.as_mut()).expect("pak state").flush_error = Some(e.to_string())
                });
                break;
            }
        }
        if let Some(f) = diverged {
            with_run(|run| run.stopped_at_divergence = Some(f));
            break;
        }
        if snap && !latest.rgba.is_empty() {
            let written = latest.write_png(&args, &args.out_dir.join(format!("snap-{field:05}.png")));
            if let (Err(e), true) = (&written, args.pad_from.is_some()) {
                stop_for_harness_failure(&args, &live::Failure::Picture(e.kind()));
            }
            written.expect("write snapshot");
            with_run(|run| run.trace.snaps.push(field));
        }
        if field.is_multiple_of(1800) {
            eprintln!("[stage-d] field {field} emulation {:.1}s", budget.used_secs());
        }
    }

    // A timeout stops at a host-dependent instant, which two replays would not share.
    with_run(|run| {
        if (run.field_script.is_some() || args.pad_from.is_some()) && !run.timed_out {
            run.final_state = Some(FinalState::read());
        }
    });

    // The shell's exit path (`fn64-shell` seal): settle Flash and persist only when the guest is intact.
    let flush_failed = args.save_dir.is_some() && {
        let crash = fn64_abi::session_crash();
        let crashed = crash.is_some();
        if !crashed {
            fn64_abi::settle_flash_at_current_time();
        }
        let not_persisted = save_file::flush_save_storage_at_exit(crash, || {
            let cartridge = fn64_abi::flush_save().map_err(|e| e.to_string());
            let pak = pak_file.as_ref().map_or(Ok(()), |(file, _)| file.flush_port_one().map_err(|e| e.to_string()));
            (cartridge, pak)
        });
        let failed = !crashed && not_persisted.is_some();
        with_run(|run| {
            let save = run.save.as_mut().expect("save state");
            save.exit_flush = Some(not_persisted.unwrap_or_else(|| "ok".to_string()));
            failed || save.pak.as_ref().is_some_and(|p| p.flush_error.is_some())
        })
    };
    with_run(|run| write_record(run, &args, None)).expect("write run.json");
    if args.device_trace {
        let mut cadence = device_cadence(&fn64_abi::copy_device_trace());
        cadence["census_per_second"] = serde_json::Value::Array(census);
        cadence["census_resume_kinds"] = serde_json::json!(fn64_runtime::RESUME_KIND_NAMES);
        cadence["census_yield_kinds"] = serde_json::json!(fn64_runtime::YIELD_KIND_NAMES);
        std::fs::write(args.out_dir.join("device-cadence.json"), cadence.to_string())
            .expect("write device-cadence.json");
    }
    drop(override_guard);
    let _ = fn64_abi::prepare_process_exit();
    // After the render worker is joined, so this is the last writer and sees
    // every worker hit; a worker panic before this exits through the hook.
    // The census is secondary evidence: a failed write never replaces run.json.
    if let Some(census) = CENSUS.get() {
        use fn64_diag::exception::{finish_first_fault, HandlerOutcome};
        let bounded = with_run(|run| run.timed_out || run.exception_storm || run.stopped_at_divergence.is_some() || run.stopped_by_reader.is_some());
        finish_first_fault(if bounded { HandlerOutcome::Cutoff } else { HandlerOutcome::Exit });
        write_census(census);
    }
    if flush_failed {
        eprintln!("[stage-d] a save flush failed; see run.json save");
        std::process::exit(5);
    }
}

/// Through the handle opened at arm time, serialized with the panic hook's
/// write by [`fn64_diag::CensusFile`].
fn write_census(census: &fn64_diag::CensusFile) {
    if let Err(e) = census.write_snapshot() {
        let _ = writeln!(std::io::stderr(), "[stage-d] diag-census.json write failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: [&str; 6] = ["--rom", "r", "--out-dir", "o", "--policy", "p"];

    fn parsed(extra: &[&str]) -> Result<Args, String> {
        let args: Vec<String> = REQUIRED.iter().chain(extra).map(|s| s.to_string()).collect();
        std::panic::catch_unwind(|| parse_args(args)).map_err(|e| match e.downcast::<String>() {
            Ok(message) => *message,
            Err(e) => e.downcast_ref::<&str>().expect("string panic").to_string(),
        })
    }

    fn empty_run() -> Run {
        Run {
            started: Instant::now(),
            cart_id: None,
            rom_sha256: None,
            trace: Trace::default(),
            timed_out: false,
            stopped_at_divergence: None,
            stopped_by_reader: None,
            exception_storm: false,
            cap_kind: "thread_cpu",
            emulation_secs: 0.5,
            save: None,
            save_binding: None,
            accessory: None,
            field_script: None,
            final_state: None,
            clock_shift: None,
            power_on: None,
            timing_stamp: None,
            audio_stages: None,
        }
    }

    #[test]
    fn rcp_history_is_opt_in_and_rejects_ambiguous_windows() {
        assert!(parsed(&[]).unwrap().rcp_trace.is_none());
        assert!(parsed(&["--rcp-trace", "5:9:0:100"]).unwrap().rcp_trace.is_some());
        assert!(parsed(&["--rcp-trace", "0:0"]).is_err());
        assert!(parsed(&["--rcp-trace", "1:2", "--rcp-trace", "2:3"]).is_err());
    }

    #[test]
    fn a_control_stops_only_where_an_ordinary_run_differs() {
        let path = std::env::temp_dir().join(format!("fn64-stage-d-reference-{}.json", std::process::id()));
        let reference = |schema: Option<&str>| {
            let mut run = serde_json::json!({"trace": {"frame": ["", "00ff"]}});
            if let Some(schema) = schema {
                run["schema"] = schema.into();
            }
            std::fs::write(&path, run.to_string()).unwrap();
            parsed(&["--stop-on-divergence-from", path.to_str().unwrap()]).map(|args| args.stop_on_divergence_from)
        };
        assert_eq!(reference(Some("fn64.stage-d.run.v1")).unwrap().unwrap(), ["", "00ff"]);
        for schema in [None, Some(UNCHECKED_SCHEMA), Some(SHIFTED_SCHEMA), Some("fn64.stage-d.run.v2")] {
            let why = reference(schema).err().unwrap();
            assert!(why.contains("is not a fn64.stage-d.run.v1 record"), "{why}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_record_never_writes_into_a_file_that_was_there() {
        let dir = std::env::temp_dir().join(format!("fn64-stage-d-replace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (kept, path) = (dir.join("kept"), dir.join("run.json"));
        std::fs::write(&kept, "kept").unwrap();
        std::fs::hard_link(&kept, dir.join("run.json.tmp")).unwrap();
        std::os::unix::fs::symlink(&kept, &path).unwrap();
        for text in ["first", "second"] {
            replace_file(&path, text.as_bytes()).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no scratch file is left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_clock_shift_is_opt_in_and_given_once() {
        assert!(parsed(&[]).unwrap().diag_clock_shift.is_none());
        assert_eq!(parsed(&["--diag-clock-shift", "7"]).unwrap().diag_clock_shift, Some(7));
        for extra in [&["0"][..], &["-7"], &["7", "--diag-clock-shift", "8"]] {
            assert!(parsed(&[&["--diag-clock-shift"], extra].concat()).is_err(), "{extra:?}");
        }
    }

    #[test]
    fn an_unchecked_stamp_is_opt_in_needs_a_script_and_has_a_schema_no_scorer_knows() {
        let parse = |player: [&str; 2], extra: &[&str]| {
            let args: Vec<String> =
                ["--rom", "r", "--out-dir", "o"].iter().chain(&player).chain(extra).map(|s| s.to_string()).collect();
            std::panic::catch_unwind(|| parse_args(args)).ok()
        };
        let script = ["--field-scripts", "t"];
        let schema = |extra: &[&str]| parse(script, extra).unwrap().schema();
        assert_eq!(schema(&[]), "fn64.stage-d.run.v1");
        assert_eq!(schema(&["--diag-unchecked-stamp"]), "fn64.stage-d.unchecked-stamp-run.v1");
        assert_eq!(schema(&["--diag-unchecked-stamp", "--diag-clock-shift", "7"]), "fn64.stage-d.unchecked-stamp-run.v1");
        assert!(parse(["--policy", "p"], &["--diag-unchecked-stamp"]).is_none());
    }

    #[test]
    fn a_clock_shift_is_added_to_the_default_count_and_wraps() {
        let count = |default, ticks| ClockShift::after(default, ticks).entry_count;
        assert_eq!(count(22_602_297, 7), 22_602_304);
        assert_eq!((count(u32::MAX - 2, 7), count(u32::MAX, 1)), (4, 0));
    }

    #[test]
    fn a_forced_save_type_is_recorded_only_when_given() {
        let recorded = |extra: &[&str]| {
            let args = parsed(extra).unwrap();
            let id = (String::new(), String::new());
            let record = serde_json::to_value(record(&empty_run(), &args, &id, None)).unwrap();
            record.get("save_type_override").cloned()
        };
        assert_eq!(recorded(&[]), None);
        assert_eq!(recorded(&["--save-type", "eeprom4k"]), Some("Eeprom4k".into()));
    }

    #[test]
    fn declared_accessories_are_opt_in_and_fresh_per_role() {
        assert!(parsed(&[]).unwrap().save_chips.is_none());
        let args = parsed(&["--save-chips", "a", "--save-manifest", "m"]).unwrap();
        assert_eq!(args.save_chips, Some(PathBuf::from("a")));
        for extra in [["--save-chips", "a", "--save-dir", "dir"], ["--save-chips", "a", "--save-chips", "b"]] {
            assert!(parsed(&extra).is_err());
        }
    }

    #[test]
    fn default_pak_is_opt_in_validated_and_mutually_exclusive_with_other_pak_modes() {
        assert_eq!(parsed(&[]).unwrap().default_pak, DefaultPak::None);
        assert_eq!(parsed(&["--default-pak", "none"]).unwrap().default_pak, DefaultPak::None);
        assert_eq!(parsed(&["--default-pak", "no-save"]).unwrap().default_pak, DefaultPak::NoSave);
        assert_eq!(
            parsed(&["--default-pak", "no-save", "--save-manifest", "m"]).unwrap().default_pak,
            DefaultPak::NoSave
        );
        assert_eq!(
            parsed(&["--default-pak", "no-save", "--save-type", "eeprom4k"]).unwrap().default_pak,
            DefaultPak::NoSave
        );
        for bad in [
            &["--default-pak", "bogus"][..],
            &["--default-pak", "no-save", "--default-pak", "none"],
            &["--default-pak", "no-save", "--save-dir", "d"],
            &["--default-pak", "no-save", "--save-dir", "d", "--controller-pak"],
            &["--default-pak", "no-save", "--save-chips", "c"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
        let script_with_pak: Vec<String> = ["--rom", "r", "--out-dir", "o", "--field-scripts", "t", "--default-pak", "no-save"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(std::panic::catch_unwind(|| parse_args(script_with_pak)).is_err());
    }

    #[test]
    fn a_script_replaces_the_policy_and_takes_no_other_setup() {
        let parse = |args: &[&str]| {
            let args: Vec<String> = ["--rom", "r", "--out-dir", "o"].iter().chain(args).map(|s| s.to_string()).collect();
            std::panic::catch_unwind(|| parse_args(args)).ok()
        };
        let script = ["--field-scripts", "t"];
        let args = parse(&script).unwrap();
        assert_eq!((args.policy, args.field_scripts), (None, Some(PathBuf::from("t"))));
        assert!(parse(&["--policy", "p"]).unwrap().field_scripts.is_none());
        assert!(parse(&[]).is_none(), "one of the two is required");
        for extra in [
            ["--policy", "p"], ["--field-scripts", "t"], ["--save-dir", "d"], ["--save-chips", "c"],
            ["--save-manifest", "m"], ["--save-type", "sram"],
        ] {
            assert!(parse(&[script, extra].concat()).is_none(), "{extra:?}");
        }
    }

    #[test]
    fn save_manifest_is_off_by_default_and_given_at_most_once() {
        assert!(parsed(&[]).unwrap().save_manifest.is_none());
        assert_eq!(parsed(&["--save-manifest", "m"]).unwrap().save_manifest, Some(PathBuf::from("m")));
        for second in ["m", "n"] {
            let why = parsed(&["--save-manifest", "m", "--save-manifest", second]).err().unwrap();
            assert!(why.contains("given twice"), "{why}");
        }
        assert!(parsed(&["--save-manifest"]).err().unwrap().contains("needs a value"));
    }

    #[test]
    fn save_manifest_excludes_save_type_in_either_order() {
        for extra in [
            ["--save-manifest", "m", "--save-type", "sram"],
            ["--save-type", "eeprom4k", "--save-manifest", "m"],
        ] {
            let why = parsed(&extra).err().unwrap();
            assert!(why.contains("--save-manifest and --save-type"), "{why}");
        }
        assert_eq!(parsed(&["--save-type", "flash"]).unwrap().save_type, Some(fn64_runtime::SaveType::FlashRam));
    }

    #[test]
    fn run_record_without_a_manifest_is_byte_for_byte_the_v1_record() {
        let args = parsed(&[]).unwrap();
        let run = empty_run();
        let id = ("policy".to_string(), "sha".to_string());
        let mut record = record(&run, &args, &id, None);
        record.wall_secs = 1.5;
        // Captured from the record as written before `--save-manifest` existed.
        assert_eq!(serde_json::to_string(&record).unwrap(), concat!(
            r#"{"schema":"fn64.stage-d.run.v1","cart_id":null,"rom_sha256":null,"policy":"policy","policy_sha256":"sha","#,
            r#""target_fields":10800,"vi_fields":0,"mute_from":null,"timed_out":false,"stopped_at_divergence":null,"#,
            r#""cap_kind":"thread_cpu","cap_secs":900,"emulation_secs":0.5,"wall_secs":1.5,"crash":null,"#,
            r#""ai_rate_hz":null,"save":null,"trace":{"frame":[],"flags":[],"polls":[],"holds":[],"ai_buffers":[],"#,
            r#""audio_nonzero":[],"ai_rate_changes":[],"si_dma":[],"gfx_tasks":0,"snaps":[]}}"#,
        ));
    }

    #[test]
    fn audio_stage_rows_line_up_with_their_columns_and_carry_only_counts() {
        let output = fn64_abi::AudioOutputStats {
            ai_buffers: 1,
            backend_buffers: 2,
            samples: 3,
            nonzero_samples: 4,
            min: Some(-5),
            max: Some(5),
        };
        let mut tasks = fn64_abi::RspTaskStarts::default();
        (tasks.shim.audio, tasks.raw_kick.audio) = (2, 3);
        (tasks.shim.other, tasks.raw_kick.other, tasks.raw_kick.gfx) = (4, 5, 99);
        let stages = fn64_abi::AudioStageCounts { silent_rsp_zero: 7, ..Default::default() };

        let json = audio_stages_json(&[audio_stage_row(output, tasks, stages)]);
        let columns = json["columns"].as_array().unwrap();
        let row = json["cumulative"][0].as_array().unwrap();
        assert_eq!(columns.len(), row.len());
        let value = |name: &str| row[columns.iter().position(|c| c == name).unwrap()].as_u64().unwrap();
        assert_eq!(value("ai_buffers"), 1);
        assert_eq!(value("nonzero_samples"), 4);
        assert_eq!(value("audio_tasks"), 5);
        assert_eq!(value("other_tasks"), 9);
        assert_eq!(value("silent_rsp_zero"), 7);
        assert_eq!(value("dropped_dmas"), 0);
        assert_eq!(json.as_object().unwrap().len(), 4, "schema, bucket size, columns, counts");
    }
}
