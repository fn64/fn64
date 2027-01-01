//! Headless dynamic or generated boot of one ROM with a shared field pump, trace, run
//! record and stall diagnostics. A library so other drivers reuse the pump.

// Shared with tools/corpus-reel and tools/stage-d.
#[allow(dead_code)]
#[path = "../../corpus-reel/src/boot.rs"]
mod boot;
mod cpu_trace;
#[cfg(target_os = "macos")]
mod flagship;
mod panic_counters;
#[cfg(feature = "turn-check")]
pub mod turn_check;
pub use boot::GeneratedProgram;
use fn64_runtime::CacheModel;
pub use fn64_runtime::TimingRevision;

use fn64_boot_harness::field_replay::{
    delivery_hash, fnv1a_64, pump_to_vi, Deliveries, FieldScript, HeadlessPolicy, ReplayClock,
    TimingStamp,
};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Checkout stamped by probe-at-main.sh or build-aot-gate.sh.
/// Any other build is `unstamped`: a build script cannot see edits in path
/// dependencies, so it could not truthfully claim a clean tree.
const FN64_SHA: &str = match option_env!("FN64_BUILD_SHA") {
    Some(sha) => sha,
    None => "unstamped",
};
const FN64_DIRTY: &str = match option_env!("FN64_BUILD_DIRTY") {
    Some(dirty) => dirty,
    None => "unknown",
};

/// Checked at compile time by cache-enabled field drivers, before publication.
pub const CACHE_REVISION: &[u8] = match option_env!("FN64_AOT_CACHE_REVISION") {
    Some(revision) => revision.as_bytes(),
    None => b"",
};

const VI_FIELD_NS: u64 = 16_666_667;
const PRESENT_BUDGET_MS: f64 = VI_FIELD_NS as f64 / 1_000_000.0;
const RECORD_SCHEMA: &str = "fn64.k10-probe.run.v1";

#[derive(Clone, Copy)]
enum RunOutcome {
    Completed,
    TimedOut,
    /// `FN64_EXC_STORM_CUTOFF` tripped.
    ExceptionStorm,
    /// The guest printed the `--stop-after-text` string.
    TextStop,
    SkippedHostKernel,
}

impl RunOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::TimedOut => "timed_out",
            Self::ExceptionStorm => fn64_diag::exception::ExceptionStorm::TAG,
            Self::TextStop => "text_stop",
            Self::SkippedHostKernel => "skipped_host_kernel",
        }
    }
}

static PUBLISHED: panic_counters::Published = panic_counters::Published::new();
static PANIC_PRINTED: AtomicBool = AtomicBool::new(false);
static HOOK_INSTALLED: std::sync::Once = std::sync::Once::new();
static DIAG_CENSUS: std::sync::OnceLock<fn64_diag::CensusFile> = std::sync::OnceLock::new();

/// Prints one `panic_counters:` line on the first panic, then chains to the
/// previous hook (so `panicked at` and the nonzero exit stay). The hook reads
/// only the lock-free [`PUBLISHED`] snapshot: the panic may have fired with a
/// runtime lock held. With `--diag-census` it also counts the panic as a
/// refusal and rewrites the census; `fn64_diag` never panics while holding its
/// table lock, and [`fn64_diag::CensusFile`] serializes this write with the
/// exit write.
fn install_counter_panic_hook() {
    HOOK_INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !PANIC_PRINTED.swap(true, Relaxed) {
                // Best effort: a failed stderr write must not stop the chain to
                // `prev`, which keeps the original message and exit status.
                let _ = match PUBLISHED.read() {
                    Some(counters) => writeln!(std::io::stderr(), "{counters}"),
                    None => writeln!(
                        std::io::stderr(),
                        "[fn64-k10-probe] panic_counters: unavailable (counters mid-update)"
                    ),
                };
            }
            if let Some(census) = DIAG_CENSUS.get() {
                let message = info
                    .payload()
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| info.payload().downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                let file = info
                    .location()
                    .map_or_else(String::new, |l| fn64_diag::normalize_location(l.file()));
                fn64_diag::hit_with(fn64_diag::Kind::Refusal, "panic", || {
                    format!("{file}: {}", fn64_diag::normalize_message(&message))
                });
                if let Err(err) = census.write_snapshot() {
                    let _ = writeln!(
                        std::io::stderr(),
                        "[fn64-k10-probe] diag-census: panic-hook write failed: {err}"
                    );
                }
            }
            prev(info);
        }));
    });
}

fn write_diag_census() {
    if let Some(census) = DIAG_CENSUS.get() {
        census
            .write_snapshot()
            .unwrap_or_else(|err| panic!("write --diag-census: {err}"));
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Opens `path` for writing without truncating it and refuses it when it is the
/// same file as anything in `claimed` (compared by open handle, so hard links,
/// symlinks and `..` spellings all match). The caller truncates only after
/// every output has been checked.
fn claim_output(
    flag: &'static str,
    path: &Path,
    claimed: &mut Vec<(&'static str, same_file::Handle)>,
) -> std::fs::File {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap_or_else(|err| panic!("open {flag} {}: {err}", path.display()));
    let handle = same_file::Handle::from_file(file.try_clone().expect("clone output handle"))
        .unwrap_or_else(|err| panic!("identify {flag} {}: {err}", path.display()));
    if let Some((other, _)) = claimed.iter().find(|(_, seen)| *seen == handle) {
        panic!(
            "{flag} {} is the same file as {other}; refusing to overwrite it",
            path.display()
        );
    }
    claimed.push((flag, handle));
    file
}

fn write_record(file: &mut std::fs::File, record: &serde_json::Value) {
    use std::io::Seek as _;
    file.set_len(0).expect("truncate --record");
    file.rewind().expect("rewind --record");
    file.write_all(&serde_json::to_vec_pretty(record).expect("serialize --record"))
        .expect("write --record");
}

/// Attach the cartridge debug port and copy its text to `file` as it arrives, so
/// a panic keeps what came before it. The flag rises once `stop` was printed.
fn attach_debug_text(mut file: std::fs::File, stop: Option<String>) -> Rc<Cell<bool>> {
    let stopped = Rc::new(Cell::new(false));
    let raise = stopped.clone();
    let mut tail = Vec::new();
    fn64_abi::attach_debug_port(move |text| {
        file.write_all(text).expect("--debug-text write");
        let Some(stop) = stop.as_deref().map(str::as_bytes) else {
            return;
        };
        tail.extend_from_slice(text);
        if tail.windows(stop.len()).any(|window| window == stop) {
            raise.set(true);
        }
        tail.drain(..tail.len().saturating_sub(stop.len()));
    });
    stopped
}

#[derive(Default)]
struct TimingWindow {
    samples_ms: Vec<f64>,
}

struct TimingStats {
    samples: usize,
    median_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

impl TimingWindow {
    fn record(&mut self, dur: Duration) {
        self.samples_ms.push(dur.as_secs_f64() * 1000.0);
    }

    fn take_stats(&mut self) -> Option<TimingStats> {
        if self.samples_ms.is_empty() {
            return None;
        }
        self.samples_ms.sort_by(|a, b| a.total_cmp(b));
        let n = self.samples_ms.len();
        let pct = |num: usize, den: usize| -> f64 {
            let idx = ((n - 1) * num) / den;
            self.samples_ms[idx]
        };
        let stats = TimingStats {
            samples: n,
            median_ms: pct(50, 100),
            p95_ms: pct(95, 100),
            p99_ms: pct(99, 100),
            max_ms: self.samples_ms[n - 1],
        };
        self.samples_ms.clear();
        Some(stats)
    }
}

fn format_stats(stats: &Option<TimingStats>) -> String {
    stats.as_ref().map_or_else(
        || "none".to_string(),
        |s| {
            format!(
                "n={} p50={:.1} p95={:.1} p99={:.1} max={:.1}{}",
                s.samples,
                s.median_ms,
                s.p95_ms,
                s.p99_ms,
                s.max_ms,
                if s.max_ms <= PRESENT_BUDGET_MS {
                    String::new()
                } else {
                    format!(" OVER-{PRESENT_BUDGET_MS:.1}ms")
                },
            )
        },
    )
}

/// One row per pump, written after the post-VI drain so a field's final
/// present is in its own row. `field` advances by `max(1, vi)` per pump, so
/// `vi` (the interrupt count) is the continuity check. Unbuffered: rows
/// written before a panic or abort survive it.
fn write_field_trace_row(
    trace: &mut std::fs::File,
    pump: u64,
    field: u64,
    presents: u64,
    present_hash: u64,
    cpu_trace: bool,
) {
    let (gfx, aud) = fn64_abi::task_counts();
    let dts = fn64_abi::device_trace_summary();
    let rdram = fn64_abi::copy_registered_physical_rdram_logical()
        .map(|bytes| fnv1a_64(&bytes))
        .expect("--field-trace needs registered physical RDRAM");
    let cpu = if cpu_trace {
        cpu_trace::columns(
            &fn64_abi::recompiled::copy_canonical_thread_publications_v1(),
            &fn64_cpu_runtime::cpi::icache_tags(),
            cpu_trace::Pending::read(),
        )
    } else {
        String::new()
    };
    writeln!(
        trace,
        "pump={pump} field={field} vi={} sim={} pi={} si={} ai={} sp={} gfx={gfx} aud={aud} presents={presents} present_hash={present_hash:016x} rdram={rdram:016x}{cpu}",
        dts.vi_interrupts,
        fn64_abi::sim_time(),
        dts.pi_dma_started,
        dts.si_dma_started,
        dts.ai_dma_started,
        dts.sp_tasks_admitted,
    )
    .expect("--field-trace write");
}

/// CPU seconds of the calling thread. Guest threads run as coroutines on the
/// pump thread; the `fn64-rdp` render worker is excluded.
#[cfg(unix)]
fn thread_cpu_secs() -> Option<f64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid out-pointer for the duration of the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    (rc == 0).then_some(ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9)
}

#[cfg(not(unix))]
fn thread_cpu_secs() -> Option<f64> {
    None
}

fn audio_disabled_by_request() -> bool {
    std::env::var_os("FN64_NO_AUDIO").is_some()
}

/// The host's audio device, or `None` under `FN64_NO_AUDIO`.
fn host_audio() -> Option<Box<dyn fn64_audio::AudioBackend>> {
    if audio_disabled_by_request() {
        println!("[fn64-k10-probe] FN64_NO_AUDIO set -- audio output disabled");
        return None;
    }
    use fn64_audio::{AudioBackend as _, AudioConfig, CpalBackend};
    const N64_BOOT_AI_RATE_HZ: u32 = 32_000;
    let mut backend = CpalBackend::new();
    match backend.create(&AudioConfig::new(N64_BOOT_AI_RATE_HZ, 2)) {
        Ok(()) => {
            let stream_rate = backend
                .stream_rate_hz()
                .unwrap_or_else(|| fn64_audio::HostSampleRateHz::new(N64_BOOT_AI_RATE_HZ));
            println!(
                "[fn64-k10-probe] audio output wired (cpal, guest {N64_BOOT_AI_RATE_HZ} Hz -> stream {stream_rate} Hz stereo)"
            );
            Some(Box::new(backend))
        }
        Err(e) => {
            eprintln!("[fn64-k10-probe] audio output unavailable ({e})");
            std::process::exit(1);
        }
    }
}

/// Per-image native execution counter supplied by a generated AOT probe driver.
pub struct NativeImageCounter {
    pub origin: fn64_cpu_runtime::CodeOrigin,
    pub start: u32,
    pub end: u32,
    pub instructions: &'static std::sync::atomic::AtomicU64,
}

pub struct GeneratedProbe {
    pub program: GeneratedProgram,
    pub profile: &'static str,
    pub fn64_sha: &'static str,
    pub dirty: &'static str,
    pub charged: &'static std::sync::atomic::AtomicU64,
    pub gap_charged: Option<&'static std::sync::atomic::AtomicU64>,
    pub staged_words_by_origin: [u64; fn64_cpu_runtime::CodeOrigin::COUNT],
    pub native_images: &'static [NativeImageCounter],
}

pub fn run() {
    run_tapped(None);
}

pub fn run_generated(probe: GeneratedProbe) {
    assert_ne!(
        FN64_SHA, "unstamped",
        "build K10 with build-aot-gate.sh --k10"
    );
    assert_eq!(
        probe.fn64_sha, FN64_SHA,
        "generator and K10 revisions differ"
    );
    assert_eq!(
        probe.dirty, FN64_DIRTY,
        "generator and K10 tree states differ"
    );
    #[cfg(target_os = "macos")]
    if std::env::args().nth(1).as_deref() == Some("--flagship") {
        return flagship::run(probe);
    }
    run_tapped(Some(probe));
}

fn run_tapped(generated: Option<GeneratedProbe>) {
    #[cfg(feature = "turn-check")]
    let finished = turn_check::run(|| run_probe(generated));
    #[cfg(not(feature = "turn-check"))]
    let finished = run_probe(generated);
    finished.write();
    #[cfg(feature = "turn-check")]
    turn_check::exit_unless_clean();
}

/// A run whose guest work is done. Its record and its `done` line are still to be
/// written, because a check can void the run first.
struct Finished {
    #[cfg(feature = "turn-check")]
    trace: Option<std::fs::File>,
    write: Box<dyn FnOnce()>,
}

impl Finished {
    fn write(self) {
        (self.write)();
    }

    /// The record is empty from the start of the run. The trace is not.
    #[cfg(feature = "turn-check")]
    fn void(self) {
        if let Some(trace) = self.trace {
            trace
                .set_len(0)
                .expect("empty the --field-trace of a void run");
        }
    }
}

fn run_probe(generated: Option<GeneratedProbe>) -> Finished {
    install_counter_panic_hook();
    let mut rom_path: Option<PathBuf> = None;
    let mut target_fields: u64 = 600;
    let mut save_type_explicit = false;
    let mut save_type = fn64_runtime::SaveType::SramBanked;
    let mut pace_60hz = false;
    let mut press_a_at: Option<u64> = None;
    let mut timeout_secs: u64 = 120;
    let mut sample_wait_pc = false;
    let mut only_guest_kernel = false;
    let mut host_kernel = false;
    let mut diag_entry_count: Option<u32> = None;
    let mut diag_ipl3_stage2 = false;
    let mut caches = CacheModel::Coherent;
    let mut device_trace = false;
    let mut field_trace_path: Option<PathBuf> = None;
    let mut cpu_trace = false;
    let mut field_replay_path = None;
    let mut record_path: Option<PathBuf> = None;
    let mut diag_census_path: Option<PathBuf> = None;
    let mut thread_pcs = false;
    let mut dynamic_telemetry = true;
    let mut debug_text_path: Option<PathBuf> = None;
    let mut stop_after_text: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rom" => rom_path = Some(PathBuf::from(args.next().expect("--rom path"))),
            "--fields" => target_fields = args.next().expect("--fields").parse().unwrap(),
            "--pace-60hz" => pace_60hz = true,
            "--sample-wait-pc" => sample_wait_pc = true,
            "--only-guest-kernel" => only_guest_kernel = true,
            "--host-kernel" => host_kernel = true,
            "--diag-ipl3-stage2" => diag_ipl3_stage2 = true,
            "--exact-cache" => caches = CacheModel::Exact,
            "--diag-entry-count" => {
                diag_entry_count = Some(args.next().expect("--diag-entry-count").parse().unwrap())
            }
            "--device-trace" => device_trace = true,
            "--thread-pcs" => thread_pcs = true,
            "--no-dynamic-telemetry" => dynamic_telemetry = false,
            "--diag-census" => {
                diag_census_path = Some(PathBuf::from(args.next().expect("--diag-census path")))
            }
            "--field-trace" => {
                field_trace_path = Some(PathBuf::from(args.next().expect("--field-trace path")))
            }
            "--cpu-trace" => cpu_trace = true,
            "--debug-text" => {
                debug_text_path = Some(PathBuf::from(args.next().expect("--debug-text path")))
            }
            "--stop-after-text" => {
                stop_after_text = Some(args.next().expect("--stop-after-text string"))
            }
            #[cfg(feature = "turn-check")]
            "--turn-cases" => turn_check::compare(&args.next().expect("--turn-cases")),
            #[cfg(feature = "turn-check")]
            "--turn-list" => turn_check::list(&args.next().expect("--turn-list path")),
            #[cfg(feature = "turn-check")]
            "--turn-save" => turn_check::save(&args.next().expect("--turn-save NUMBER=FOLDER")),
            "--field-replay" => {
                field_replay_path = Some(PathBuf::from(args.next().expect("--field-replay path")))
            }
            "--record" => record_path = Some(PathBuf::from(args.next().expect("--record path"))),
            "--press-a-at" => {
                press_a_at = Some(args.next().expect("--press-a-at").parse().unwrap())
            }
            "--timeout-secs" => {
                timeout_secs = args.next().expect("--timeout-secs").parse().unwrap()
            }
            "--save-type" => {
                save_type_explicit = true;
                save_type = match args.next().expect("--save-type").as_str() {
                    "sram" => fn64_runtime::SaveType::SramBanked,
                    "eeprom4k" => fn64_runtime::SaveType::Eeprom4k,
                    "eeprom16k" => fn64_runtime::SaveType::Eeprom16k,
                    "flash" => fn64_runtime::SaveType::FlashRam,
                    other => panic!("unknown save-type {other}"),
                };
            }
            other => panic!("unknown arg {other}"),
        }
    }
    let rom_path = rom_path.expect("usage: fn64-k10-probe --rom <path> [--fields N] [--timeout-secs S] [--pace-60hz] [--press-a-at FIELD] [--save-type sram|eeprom4k|eeprom16k|flash] [--sample-wait-pc] [--only-guest-kernel] [--host-kernel] [--diag-entry-count TICKS] [--diag-ipl3-stage2] [--exact-cache] [--device-trace] [--thread-pcs] [--diag-census PATH] [--field-trace PATH [--cpu-trace]] [--field-replay PATH] [--record PATH] [--debug-text PATH [--stop-after-text STRING]]");

    #[cfg(feature = "turn-check")]
    turn_check::start_comparing();
    assert!(
        !cpu_trace || field_trace_path.is_some(),
        "--cpu-trace adds columns to --field-trace"
    );
    assert!(
        stop_after_text
            .as_ref()
            .is_none_or(|text| debug_text_path.is_some() && !text.is_empty()),
        "--stop-after-text needs --debug-text and a nonempty string"
    );

    // Claim the output paths before booting: a skipped, panicked or killed run
    // must never leave an earlier run's record or trace for a sweep to read,
    // and no output may be the ROM or the other output.
    let mut claimed = vec![(
        "--rom",
        same_file::Handle::from_path(&rom_path)
            .unwrap_or_else(|err| panic!("open --rom {}: {err}", rom_path.display())),
    )];
    if let Some(path) = field_replay_path.as_deref() {
        assert!(
            record_path.is_some() && press_a_at.is_none(),
            "--field-replay requires --record and conflicts with --press-a-at"
        );
        claimed.push((
            "--field-replay",
            same_file::Handle::from_path(path).expect("open --field-replay"),
        ));
    }
    let mut record_file = record_path
        .as_deref()
        .map(|path| claim_output("--record", path, &mut claimed));
    let mut field_trace = field_trace_path
        .as_deref()
        .map(|path| claim_output("--field-trace", path, &mut claimed));
    let diag_census_file = diag_census_path
        .as_deref()
        .map(|path| claim_output("--diag-census", path, &mut claimed));
    let debug_text = debug_text_path
        .as_deref()
        .map(|path| claim_output("--debug-text", path, &mut claimed));
    for file in record_file
        .iter()
        .chain(field_trace.iter())
        .chain(diag_census_file.iter())
        .chain(debug_text.iter())
    {
        file.set_len(0).expect("truncate output");
    }
    drop(claimed);
    if let Some(file) = diag_census_file {
        if DIAG_CENSUS.set(fn64_diag::CensusFile::new(file)).is_err() {
            panic!("one --diag-census run per process");
        }
        fn64_diag::redact(&rom_path.to_string_lossy());
        fn64_diag::arm();
    }

    let raw_bytes = std::fs::read(&rom_path).expect("read rom");
    let file_sha256_hex = sha256_hex(&raw_bytes);
    let normalized_sha256_hex = fn64_discover_core::rom::normalize(&raw_bytes)
        .expect("normalize rom")
        .sha256;
    drop(raw_bytes);
    let native_artifact = generated
        .as_ref()
        .map(|probe| probe.program.artifact.bytes());
    let charged = generated.as_ref().map(|probe| probe.charged);
    let gap_charged = generated.as_ref().and_then(|probe| probe.gap_charged);
    let staged_words_by_origin = generated
        .as_ref()
        .map(|probe| probe.staged_words_by_origin);
    let native_images = generated.as_ref().map(|probe| probe.native_images);
    let profile = generated.as_ref().map(|probe| probe.profile);
    let execution_path = if generated.is_some() {
        "aot"
    } else {
        "dynamic"
    };
    let text_stop = debug_text.map(|file| attach_debug_text(file, stop_after_text));
    let text_stopped = || text_stop.as_ref().is_some_and(|stop| stop.get());
    let booted = boot::boot_with_program(
        &rom_path,
        boot::BootOptions {
            save_type: boot::SaveTypeChoice::from_override(save_type_explicit.then_some(save_type)),
            audio: host_audio(),
            log_tag: "fn64-k10-probe",
            wait_pc_telemetry: sample_wait_pc,
            host_kernel,
            save_storage: None,
            diag_entry_count,
            diag_ipl3_stage2,
            caches,
        },
        generated.map(|probe| probe.program),
    );
    let cart_id = booted.cart_id;
    let save_type = booted.save_type;
    let rom_sha256_hex = booted.rom_sha256_hex;
    assert_eq!(
        rom_sha256_hex,
        normalized_sha256_hex,
        "--rom {} changed between the probe's read and boot's",
        rom_path.display()
    );
    assert!(
        !cpu_trace || !booted.host_kernel,
        "--cpu-trace needs GuestKernel: a thread inside a host call publishes no registers"
    );
    let mut policy = HeadlessPolicy::dynamic(&save_type);
    policy.host_kernel = booted.host_kernel;
    policy.diag_entry_count = diag_entry_count;
    policy.diag_ipl3_stage2 = diag_ipl3_stage2;
    policy.caches = caches.stamp();
    // A paired experiment intentionally varies the runner. Only the input
    // comparison uses this digest. Stored scripts bind the actual artifact.
    let paired_policy = format!(
        "{:x}",
        sha2::digest::Output::<Sha256>::from(policy.digest())
    );
    policy.native_artifact = native_artifact;
    let timing_stamp = TimingStamp::current(
        &file_sha256_hex,
        policy.digest(),
        ReplayClock::Rust(caches.timing_revision()),
    )
    .expect("computed file digest");
    let script = field_replay_path.as_deref().map(|path| {
        let script = FieldScript::load(path, &timing_stamp).expect("invalid --field-replay");
        assert_eq!(
            script.fields(),
            target_fields,
            "--fields must equal replay length"
        );
        script
    });
    let input_provenance = script.as_ref().map_or("built-in", FieldScript::provenance);
    if let Some(trace) = field_trace.as_mut() {
        writeln!(
            trace,
            "{}",
            serde_json::json!({
                "timing_stamp": timing_stamp, "input_provenance": input_provenance,
                "rom_sha256": rom_sha256_hex, "file_sha256": file_sha256_hex,
            })
        )
        .expect("--field-trace header");
    }
    if device_trace {
        fn64_abi::set_device_trace_enabled(true);
    }
    fn64_abi::recompiled::set_dynamic_mapped_execution_telemetry_enabled(dynamic_telemetry);
    if thread_pcs {
        fn64_abi::recompiled::set_spin_telemetry_enabled(true);
    }
    let requested = serde_json::json!({
        "fields": target_fields,
        "timeout_secs": timeout_secs,
        "pace_60hz": pace_60hz,
        "press_a_at": press_a_at,
        "save_type": save_type,
        "host_kernel": host_kernel,
        "diag_entry_count": diag_entry_count,
        "diag_ipl3_stage2": diag_ipl3_stage2,
        "exact_cache": caches == CacheModel::Exact,
    });
    println!(
        "[fn64-k10-probe] fn64_sha={FN64_SHA} dirty={FN64_DIRTY} cart={cart_id} fields={target_fields} pace_60hz={pace_60hz} save={save_type}"
    );
    if only_guest_kernel && booted.host_kernel {
        println!("[fn64-k10-probe] --only-guest-kernel: HostKernel boot, not run");
        let write = move || {
            if let Some(file) = record_file.as_mut() {
                write_record(
                    file,
                    &serde_json::json!({
                            "schema": RECORD_SCHEMA,
                    "timing_stamp": timing_stamp,
                    "paired_policy": paired_policy,
                    "input_provenance": input_provenance,
                            "path": execution_path,
                            "profile": profile,
                            "fn64_sha": FN64_SHA,
                            "dirty": FN64_DIRTY,
                            "rom_sha256": rom_sha256_hex,
                            "file_sha256": file_sha256_hex,
                            "requested": requested,
                            "outcome": RunOutcome::SkippedHostKernel.as_str(),
                        }),
                );
            }
            let _ = fn64_abi::prepare_process_exit();
            write_diag_census();
        };
        return Finished {
            #[cfg(feature = "turn-check")]
            trace: field_trace,
            write: Box::new(write),
        };
    }

    let mut replay = script.map(FieldScript::install);
    let initial_vi = fn64_abi::device_trace_summary().vi_interrupts;
    let run_start = Instant::now();
    let pump_cpu_start = thread_cpu_secs();
    let deadline = Duration::from_secs(timeout_secs);
    let field_interval = Duration::from_nanos(VI_FIELD_NS);
    let mut next_deadline = Instant::now();
    let mut last_tick: Option<Instant> = None;

    let mut drain = fn64_boot_harness::GuestDrain::default();
    let mut vi_fields_pumped: u64 = 0;
    let mut last_heartbeat_field: u64 = 0;
    let mut readmissions = field_trace.as_ref().map(|_| {
        fn64_cpu_runtime::dynamic_store::take_dynamic_readmissions();
        Vec::new()
    });
    let mut frame_hashes = (field_trace.is_some() || replay.is_some()).then(Vec::new);
    let mut pumps: u64 = 0;
    let mut timed_out = false;
    let mut deliveries = Deliveries::default();
    let mut last_heartbeat_presented: u64 = 0;
    let mut first_gfx_field: Option<u64> = None;
    let mut counter_publisher = PUBLISHED.publisher();
    let mut last_audio_requested: u64 = 0;
    let mut last_audio_underrun: u64 = 0;
    let mut pump_times = TimingWindow::default();
    let mut frame_intervals = TimingWindow::default();

    while vi_fields_pumped < target_fields && run_start.elapsed() < deadline {
        if pace_60hz {
            let now = Instant::now();
            if now < next_deadline {
                std::thread::sleep(next_deadline - now);
            }
            let tick = Instant::now();
            if let Some(prev) = last_tick {
                frame_intervals.record(tick.saturating_duration_since(prev));
            }
            last_tick = Some(tick);
            next_deadline = if tick > next_deadline + field_interval {
                tick + field_interval
            } else {
                next_deadline + field_interval
            };
        }

        let pump_started = Instant::now();
        let Some(pump) = pump_to_vi(&mut drain, replay.as_mut(), |inner_steps| {
            if (inner_steps & 0x3ff) == 0 && run_start.elapsed() >= deadline {
                return true;
            }
            if fn64_diag::exception::storm().is_some() || text_stopped() {
                return true;
            }
            if let Some(at) = press_a_at {
                let btn = if (vi_fields_pumped >= at && vi_fields_pumped < at + 10)
                    || (vi_fields_pumped >= at + 60 && vi_fields_pumped < at + 70)
                {
                    0x9000
                } else {
                    0
                };
                fn64_abi::set_controller_state(0, btn, 0, 0);
            }
            false
        }) else {
            timed_out = true;
            break;
        };
        vi_fields_pumped = vi_fields_pumped.saturating_add(pump.delta_vi.max(1));
        pump_times.record(pump_started.elapsed());
        #[cfg(feature = "turn-check")]
        turn_check::set_field(vi_fields_pumped);

        pumps += 1;
        let delivered = deliveries.drain(vi_fields_pumped);
        if let Some(hashes) = &mut frame_hashes {
            hashes.push(delivery_hash(delivered));
        }
        let Deliveries {
            unique: presented_frames,
            last_hash,
            blank: last_blank,
            first_nonuniform: first_nonuniform_field,
            size: last_published_size,
            ..
        } = deliveries;

        let (snap_gfx, snap_aud) = fn64_abi::task_counts();
        if first_gfx_field.is_none() && snap_gfx > 0 {
            first_gfx_field = Some(vi_fields_pumped);
        }
        // Before the trace write, which can fail after this field was pumped.
        counter_publisher.publish(&panic_counters::Counters {
            vi_fields: vi_fields_pumped,
            vi_irqs: pump.vi_interrupts,
            blank: last_blank,
            unique_presents: presented_frames,
            gfx_tasks: snap_gfx,
            audio_tasks: snap_aud,
            first_gfx_field,
            first_nonuniform_field,
        });
        if let Some(counts) = &mut readmissions {
            counts.push(fn64_cpu_runtime::dynamic_store::take_dynamic_readmissions());
        }
        if let Some(trace) = field_trace.as_mut() {
            write_field_trace_row(
                trace,
                pumps,
                vi_fields_pumped,
                presented_frames,
                last_hash,
                cpu_trace,
            );
        }
        if vi_fields_pumped >= last_heartbeat_field.saturating_add(60) {
            let state = if last_blank { "uniform" } else { "non-uniform" };
            let scanout = fn64_abi::scanout_vi_framebuffer();
            let audio = fn64_abi::audio_output_stats();
            let stream_health = fn64_abi::audio_stream_health().unwrap_or_default();
            let requested_delta = stream_health
                .requested_sample_slots
                .get()
                .saturating_sub(last_audio_requested);
            let underrun_delta = stream_health
                .underrun_sample_slots
                .get()
                .saturating_sub(last_audio_underrun);
            let interval = frame_intervals.take_stats();
            let pump = pump_times.take_stats();
            let unique_delta = presented_frames.saturating_sub(last_heartbeat_presented);
            let audio_note = if audio_disabled_by_request() {
                " (DISABLED by FN64_NO_AUDIO -- zeros below are the flag, not the guest)"
            } else {
                ""
            };
            let underrun_pct = if requested_delta == 0 {
                0.0
            } else {
                underrun_delta as f64 * 100.0 / requested_delta as f64
            };
            let (w, h) = last_published_size;
            println!(
                "[fn64-shell] heartbeat: vi_field #{} unique_presents=+{} (total #{}) post_vi={}x{} ({}, rgba_hash={:016x}); scanout={:?}; vi_interval_ms[{}] pump_ms[{}]; audio{}: ai_buffers={} samples={} nonzero={} backend_buffers={} underrun_window={}/{} slots ({:.2}% STARVED); cumulative={}/{}",
                vi_fields_pumped,
                unique_delta,
                presented_frames,
                w,
                h,
                state,
                last_hash,
                scanout,
                format_stats(&interval),
                format_stats(&pump),
                audio_note,
                audio.ai_buffers,
                audio.samples,
                audio.nonzero_samples,
                audio.backend_buffers,
                underrun_delta,
                requested_delta,
                underrun_pct,
                stream_health.underrun_sample_slots,
                stream_health.requested_sample_slots,
            );
            let _ = std::io::stdout().flush();
            last_heartbeat_field = vi_fields_pumped;
            last_heartbeat_presented = presented_frames;
            last_audio_requested = stream_health.requested_sample_slots.get();
            last_audio_underrun = stream_health.underrun_sample_slots.get();
        }
    }

    let Deliveries {
        unique: presented_frames,
        last_hash,
        blank: last_blank,
        first_nonuniform: first_nonuniform_field,
        unsupported: unsupported_presents,
        ..
    } = deliveries;
    let pump_elapsed = run_start.elapsed().as_secs_f64();
    let pump_thread_cpu_secs = pump_cpu_start
        .zip(thread_cpu_secs())
        .map(|(start, end)| end - start);
    let pump_thread_cpu_ms_per_field = pump_thread_cpu_secs
        .filter(|_| vi_fields_pumped > 0)
        .map(|secs| secs * 1000.0 / vi_fields_pumped as f64);
    let kernel_authority = if booted.host_kernel { "host" } else { "guest" };
    let (gfx, aud) = fn64_abi::task_counts();
    let dts = fn64_abi::device_trace_summary();
    let observed_vi = dts.vi_interrupts.saturating_sub(initial_vi);
    let ds = fn64_abi::device_snapshot();
    let ec = fn64_abi::executor_control_evidence_snapshot();
    let dyn_telem = dynamic_telemetry
        .then(fn64_abi::recompiled::copy_dynamic_mapped_execution_telemetry_v1);
    let dyn_units = dyn_telem.as_ref().map(|telem| telem.aggregates.len());
    let dyn_activations = dyn_telem.as_ref().map(|telem| {
        telem
            .aggregates
            .iter()
            .map(|a| a.activations)
            .sum::<u64>()
            .saturating_add(telem.dropped_identity_activations)
    });
    let spin =
        (sample_wait_pc || thread_pcs).then(fn64_abi::recompiled::copy_spin_telemetry_snapshot);
    if vi_fields_pumped < 60 || dts.vi_interrupts == 0 || last_blank || diag_census_path.is_some() {
        let blocked_queues = ec
            .queues
            .iter()
            .filter(|q| {
                !q.queue.blocked_receivers.is_empty() || !q.queue.blocked_senders.is_empty()
            })
            .count();
        println!(
            "[fn64-k10-probe] diag: vi_irqs={} pi_dma={} si_dma={} ai_dma={} sp_dma={} sp_tasks={} rcp_started={} rcp_done={} mi_pending=0x{:02x} mi_mask=0x{:02x} vi_vsync=0x{:x} vi_intr=0x{:x} sp_status=0x{:x} dpc_status=0x{:x} pi_status=0x{:x} si_status=0x{:x} threads={} runq={} blocked_q={} events={} timers={} cp0_cnt=0x{:x} cp0_cmp=0x{:x} sim_time={} next_pri={:?} next_vi={:?} next_dev={:?}",
            dts.vi_interrupts,
            dts.pi_dma_started,
            dts.si_dma_started,
            dts.ai_dma_started,
            dts.sp_dma_started,
            dts.sp_tasks_admitted,
            dts.rcp_tasks_started,
            dts.rcp_tasks_completed,
            ds.mi_pending,
            ds.mi_mask,
            ds.vi_v_sync,
            ds.vi_intr,
            ds.sp_status,
            ds.dpc_status,
            ds.pi_status,
            ds.si_status,
            ec.threads.len(),
            ec.run_queue.len(),
            blocked_queues,
            ec.event_table.len(),
            ec.timers.firing_order.len(),
            ec.cp0_count,
            ec.cp0_compare,
            ec.sim_time,
            fn64_abi::next_runnable_priority(),
            fn64_abi::next_vi_deadline(),
            fn64_abi::next_device_deadline(),
        );
        for t in &ec.threads {
            println!(
                "[fn64-k10-probe] census.thread: id={:?} pri={:?} state={:?} started={}",
                t.id, t.priority, t.state, t.started
            );
        }
        println!("[fn64-k10-probe] census.running: {:?}", ec.running);
        for q in &ec.queues {
            let events: Vec<u32> = ec
                .event_table
                .iter()
                .filter(|e| e.queue_addr == q.address)
                .map(|e| e.event)
                .collect();
            let timers = ec
                .timers
                .firing_order
                .iter()
                .filter(|t| t.queue_addr == q.address)
                .count();
            if q.queue.blocked_receivers.is_empty() && q.queue.blocked_senders.is_empty() {
                continue;
            }
            println!(
                "[fn64-k10-probe] census.blocked_queue: addr={:?} cap={} msgs={} events={:?} timers={} receivers={:?} senders={:?}",
                q.address,
                q.queue.capacity,
                q.queue.messages.len(),
                events,
                timers,
                q.queue.blocked_receivers,
                q.queue.blocked_senders
            );
        }
        for w in ec.stopped_waits.iter().chain(ec.orphaned_waits.iter()) {
            println!("[fn64-k10-probe] census.wait: {w:?}");
        }
        println!(
            "[fn64-k10-probe] census.events: {:?}",
            ec.event_table
                .iter()
                .map(|e| (e.event, e.queue_addr))
                .collect::<Vec<_>>()
        );
        println!(
            "[fn64-k10-probe] census.timers: {}",
            ec.timers.firing_order.len()
        );
        if device_trace {
            use fn64_runtime::{DeviceTraceKind, InterruptSource};
            let trace = fn64_abi::copy_device_trace();
            let tail: Vec<String> = trace
                .iter()
                .rev()
                .filter(|e| {
                    !matches!(
                        e.kind,
                        DeviceTraceKind::ViInterrupt
                            | DeviceTraceKind::MiInterruptRaised(InterruptSource::Vi)
                            | DeviceTraceKind::MiInterruptCleared(InterruptSource::Vi)
                    )
                })
                .take(12)
                .map(|e| format!("{e:?}"))
                .collect();
            println!(
                "[fn64-k10-probe] census.device_tail: total={} {:?}",
                trace.len(),
                tail
            );
        } else {
            println!("[fn64-k10-probe] census.device_tail: retention off (--device-trace)");
        }
        if let Some(spin) = &spin {
            println!("[fn64-k10-probe] spin_telemetry: {}", spin.format_compact());
        }
    }
    let hex = |pc: Option<u32>| pc.map_or_else(|| "-".to_owned(), |pc| format!("{pc:#010x}"));
    for sample in spin
        .iter()
        .filter(|_| thread_pcs)
        .flat_map(|s| s.threads.iter())
    {
        println!(
            "[fn64-k10-probe] census.thread_pc: id={:?} turns={} last_pc={} dyn={} host_calls={} host_target={} resume_pc={} shim={}",
            sample.thread,
            sample.turns,
            hex(sample.last_pc),
            sample.last_pc_dynamic,
            sample.host_calls,
            hex(sample.last_host_target),
            hex(sample.last_host_resume_pc),
            sample.last_shim.unwrap_or("-"),
        );
    }
    fn64_abi::recompiled::report_dispatch_census();
    if fn64_abi::executor_yield_census_armed() {
        println!(
            "[fn64-k10-probe] census.yields: {:?} names={:?}",
            fn64_abi::executor_yield_census_totals(),
            fn64_runtime::YIELD_KIND_NAMES
        );
    }
    let elapsed = run_start.elapsed().as_secs_f64();
    let outcome = if fn64_diag::exception::storm().is_some() {
        RunOutcome::ExceptionStorm
    } else if text_stopped() {
        RunOutcome::TextStop
    } else if timed_out || vi_fields_pumped < target_fields {
        RunOutcome::TimedOut
    } else {
        RunOutcome::Completed
    };
    let write = move || {
        let first_gfx = first_gfx_field.map_or(-1, |f| f as i64);
        let first_nonuniform = first_nonuniform_field.map_or(-1, |f| f as i64);
        if diag_census_path.is_some() {
            let starts = fn64_abi::rsp_task_starts();
            println!(
            "[fn64-k10-probe] census.rsp_starts: shim_gfx={} shim_audio={} shim_other={} raw_gfx={} raw_audio={} raw_other={}",
            starts.shim.gfx,
            starts.shim.audio,
            starts.shim.other,
            starts.raw_kick.gfx,
            starts.raw_kick.audio,
            starts.raw_kick.other,
        );
        }
        println!(
        "[fn64-k10-probe] done: cart={cart_id} vi_fields={vi_fields_pumped} vi_irqs={} blank={last_blank} unique_presents={presented_frames} gfx_tasks={gfx} audio_tasks={aud} dyn_units={} dyn_activations={} first_gfx_field={first_gfx} first_nonuniform_field={first_nonuniform} elapsed={elapsed:.2}s fn64_sha={FN64_SHA} dirty={FN64_DIRTY} unsupported_presents={unsupported_presents} outcome={} kernel_authority={kernel_authority} pump_thread_cpu_ms_per_field={}",
        dts.vi_interrupts,
        dyn_units.map_or_else(|| "none".to_owned(), |units| units.to_string()),
        dyn_activations.map_or_else(|| "none".to_owned(), |count| count.to_string()),
        outcome.as_str(),
        pump_thread_cpu_ms_per_field.map_or_else(|| "none".to_owned(), |ms| format!("{ms:.3}")),
    );
        let generated_instructions =
            charged.map_or(0, |count| count.load(std::sync::atomic::Ordering::Relaxed));
        let canonical_instructions =
            fn64_abi::recompiled::canonical_block_charged_instructions_v1()
                .expect("installed canonical block program");
        let fps = if pump_elapsed > 0.0 {
            observed_vi as f64 / pump_elapsed
        } else {
            0.0
        };
        let last_present_hash = (presented_frames > 0).then(|| format!("{last_hash:016x}"));
        println!(
        "[fn64-k10-probe] path={execution_path} profile={} generated_instructions={generated_instructions} fields_per_second={fps:.3} last_present_hash={}",
        profile.unwrap_or("dynamic"),
        last_present_hash.as_deref().unwrap_or("none"),
    );
        if let Some(file) = record_file.as_mut() {
            let mut record = serde_json::json!({
                "schema": RECORD_SCHEMA,
                "timing_stamp": timing_stamp,
                "paired_policy": paired_policy,
                "input_provenance": input_provenance,
                "path": execution_path,
                "profile": profile,
                "generated_instructions": generated_instructions,
                "canonical_instructions": canonical_instructions,
                "observed_vi": observed_vi,
                "pump_elapsed_secs": pump_elapsed,
                "pump_thread_cpu_secs": pump_thread_cpu_secs,
                "pump_thread_cpu_ms_per_field": pump_thread_cpu_ms_per_field,
                "kernel_authority": kernel_authority,
                "fields_per_second": fps,
                "last_present_hash": last_present_hash,
                "frame_hashes": frame_hashes,
                "fn64_sha": FN64_SHA,
                "dirty": FN64_DIRTY,
                "rom_sha256": rom_sha256_hex,
                "file_sha256": file_sha256_hex,
                "requested": requested,
                "outcome": outcome.as_str(),
                "unsupported_presents": unsupported_presents,
                "vi_fields": vi_fields_pumped,
                "vi_irqs": dts.vi_interrupts,
                "pumps": pumps,
                "unique_presents": presented_frames,
                "blank": last_blank,
                "gfx_tasks": gfx,
                "audio_tasks": aud,
                "dyn_units": dyn_units,
                "dyn_activations": dyn_activations,
                "first_gfx_field": first_gfx,
                "first_nonuniform_field": first_nonuniform,
                "timed_out": matches!(outcome, RunOutcome::TimedOut),
                "elapsed_secs": elapsed,
            });
            if let Some(replay) = &replay {
                record["field_cpu_ns"] = serde_json::json!(replay.cpu_ns());
                record["field_replay_sha256"] = serde_json::json!(replay.input_sha256());
            }
            if let Some(counts) = readmissions {
                record["dynamic_readmissions"] = serde_json::json!(counts);
            }
            if let Some(staged_words) = staged_words_by_origin {
                use fn64_cpu_runtime::CodeOrigin;
                use std::sync::atomic::Ordering::Relaxed;
                let mut by_origin_instructions = [0u64; CodeOrigin::COUNT];
                let gap_instructions = gap_charged.map_or(0, |count| count.load(Relaxed));
                by_origin_instructions[CodeOrigin::ResidentGap.index()] = gap_instructions;
                let mut image_rows = Vec::new();
                let mut image_total = 0u64;
                for image in native_images.unwrap_or(&[]) {
                    let instructions = image.instructions.load(Relaxed);
                    by_origin_instructions[image.origin.index()] += instructions;
                    image_total += instructions;
                    image_rows.push(serde_json::json!({
                        "origin": image.origin.as_str(),
                        "start": format!("{:#010x}", image.start),
                        "end": format!("{:#010x}", image.end),
                        "words": (image.end.saturating_sub(image.start)) / 4,
                        "instructions": instructions,
                    }));
                }
                by_origin_instructions[CodeOrigin::ProvenResident.index()] =
                    generated_instructions.saturating_sub(gap_instructions + image_total);
                let mut native_by_origin = serde_json::Map::new();
                for origin in CodeOrigin::ALL {
                    native_by_origin.insert(
                        origin.as_str().to_owned(),
                        serde_json::json!({
                            "instructions": by_origin_instructions[origin.index()],
                            "staged_words": staged_words[origin.index()],
                        }),
                    );
                }
                record["native_by_origin"] = serde_json::Value::Object(native_by_origin);
                record["native_images"] = serde_json::Value::Array(image_rows);
            }
            write_record(file, &record);
        }
        drop(replay);
        // After the render worker is joined, so its last hits are in the census.
        let _ = fn64_abi::prepare_process_exit();
        write_diag_census();
        assert!(
            charged.is_none() || generated_instructions > 0,
            "AOT probe charged zero generated instructions"
        );
    };
    Finished {
        #[cfg(feature = "turn-check")]
        trace: field_trace,
        write: Box::new(write),
    }
}
