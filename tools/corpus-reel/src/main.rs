//! Boot one ROM headlessly in emulated time and capture a poster, an MP4 with
//! audio, and a JSON record. Title-agnostic: all input comes from a data file.

mod boot;
mod capture;
mod script;

use capture::{
    is_non_black, is_uniform_rgba, scale_to_output, AudioCapture, PosterTracker, VideoSink,
    AUDIO_OUT_RATE_HZ, OUT_HEIGHT, OUT_WIDTH,
};
use script::{InputScript, PadState};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const DEVICE_ADVANCES_PER_PUMP: u32 = 4096;
const POSTER_CUTOFF_SECS: u64 = 10;
const SCHEMA: &str = "fn64.corpus-reel.capture.v1";

/// CPU seconds consumed by every thread of this process, or `None` where the
/// platform has no process CPU clock here (the cap then falls back to wall time).
/// Whole-process, not the emulation thread: the main thread parks while the
/// `fn64-rdp` render worker runs, so a main-thread clock stops counting exactly
/// when rendering dominates and the cap never fires.
#[cfg(unix)]
fn process_cpu_secs() -> Option<f64> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid out-pointer for the duration of the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    (rc == 0).then_some(ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9)
}

#[cfg(not(unix))]
fn process_cpu_secs() -> Option<f64> {
    None
}

/// Budget clock for `--timeout-secs`. Process CPU time measures work done
/// independent of host load: a capture that is merely descheduled does not burn
/// budget and is not scored as a timeout.
struct Budget {
    wall_start: Instant,
    cpu_start: Option<f64>,
}

impl Budget {
    fn new() -> Self {
        Self { wall_start: Instant::now(), cpu_start: process_cpu_secs() }
    }

    fn used_secs(&self) -> f64 {
        match (self.cpu_start, process_cpu_secs()) {
            (Some(start), Some(now)) => now - start,
            _ => self.wall_start.elapsed().as_secs_f64(),
        }
    }

    fn kind(&self) -> &'static str {
        if self.cpu_start.is_some() { "process_cpu" } else { "wall" }
    }
}

#[derive(Clone)]
struct Args {
    rom: PathBuf,
    out_dir: PathBuf,
    fields: u64,
    input: Option<PathBuf>,
    save_type: Option<fn64_runtime::SaveType>,
    timeout_secs: u64,
    ffmpeg: PathBuf,
    diag_census: bool,
}

fn parse_args() -> Args {
    let mut rom = None;
    let mut out_dir = None;
    let mut fields = 1800u64;
    let mut input = None;
    let mut save_type = None;
    let mut timeout_secs = 120u64;
    let mut ffmpeg = PathBuf::from("ffmpeg");
    let mut diag_census = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().unwrap_or_else(|| panic!("{name} needs a value"));
        match arg.as_str() {
            "--rom" => rom = Some(PathBuf::from(value("--rom"))),
            "--out-dir" => out_dir = Some(PathBuf::from(value("--out-dir"))),
            "--fields" => fields = value("--fields").parse().expect("--fields integer"),
            "--input" => input = Some(PathBuf::from(value("--input"))),
            "--timeout-secs" => {
                timeout_secs = value("--timeout-secs").parse().expect("--timeout-secs integer")
            }
            "--ffmpeg" => ffmpeg = PathBuf::from(value("--ffmpeg")),
            "--diag-census" => diag_census = true,
            "--save-type" => {
                save_type = Some(match value("--save-type").as_str() {
                    "sram" => fn64_runtime::SaveType::SramBanked,
                    "eeprom4k" => fn64_runtime::SaveType::Eeprom4k,
                    "eeprom16k" => fn64_runtime::SaveType::Eeprom16k,
                    "flash" => fn64_runtime::SaveType::FlashRam,
                    other => panic!("unknown --save-type {other}"),
                })
            }
            other => panic!("unknown argument {other}"),
        }
    }
    Args {
        rom: rom.expect("usage: fn64-corpus-reel --rom <path> --out-dir <dir> [--fields N] [--input script.toml] [--save-type T]"),
        out_dir: out_dir.expect("--out-dir is required"),
        fields,
        input,
        save_type,
        timeout_secs,
        ffmpeg,
        diag_census,
    }
}

#[derive(Clone, Serialize)]
struct CrashInfo {
    phase: &'static str,
    location: String,
    message: String,
    /// Field in progress when the panic fired (the last frame written is one earlier).
    field: u64,
}

#[derive(Serialize)]
struct InputRecord {
    name: String,
    sha256: String,
    nonneutral_fields: u64,
    first_nonneutral_field: Option<u64>,
}

#[derive(Serialize)]
struct Record {
    schema: &'static str,
    cart_id: Option<String>,
    rom_sha256: Option<String>,
    save_type: Option<String>,
    target_fields: u64,
    vi_fields: u64,
    vi_interrupts: u64,
    frames_captured: u64,
    unique_presents: u64,
    non_black_frames: u64,
    first_non_black_field: Option<u64>,
    last_non_black_field: Option<u64>,
    poster_field: Option<u64>,
    poster_reason: Option<&'static str>,
    gfx_tasks: u64,
    audio_tasks: u64,
    ai_buffers: u64,
    audio_nonzero_samples: u64,
    guest_audio_seconds: f64,
    out_width: usize,
    out_height: usize,
    fps: u64,
    audio_rate_hz: u32,
    video_sha256: Option<String>,
    poster_sha256: Option<String>,
    timed_out: bool,
    cap_kind: &'static str,
    cap_secs: u64,
    emulation_secs_used: f64,
    crash: Option<CrashInfo>,
    last_frame_before_crash: Option<u64>,
    input: InputRecord,
    wall_secs: f64,
}

/// Last ABI counters sampled between fields. A panic hook must not call back
/// into the ABI: its thread-local executor may be mid-borrow, and a panic
/// inside a hook aborts the process.
#[derive(Clone, Copy, Default)]
struct AbiSample {
    gfx_tasks: u64,
    audio_tasks: u64,
    vi_interrupts: u64,
    ai_buffers: u64,
    audio_nonzero_samples: u64,
}

struct Run {
    script: InputScript,
    started: Instant,
    sink: Option<VideoSink>,
    poster: PosterTracker,
    audio: AudioCapture,
    boot: Option<boot::BootInfo>,
    abi: AbiSample,
    frame: Vec<u8>,
    frame_non_black: bool,
    frames: u64,
    vi_fields: u64,
    unique_presents: u64,
    non_black_frames: u64,
    first_non_black: Option<u64>,
    last_non_black: Option<u64>,
    last_src: Vec<u8>,
    last_src_size: (u32, u32),
    last_src_hash: u64,
    frame_hashes: Vec<u64>,
    timed_out: bool,
    cap_kind: &'static str,
    budget_used_secs: f64,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

impl Run {
    fn emit_frame(&mut self) {
        let field = self.frames;
        if self.frame_non_black {
            self.non_black_frames += 1;
            self.first_non_black.get_or_insert(field);
            self.last_non_black = Some(field);
        }
        self.poster.observe(
            field,
            &self.frame,
            self.frame_non_black,
            POSTER_CUTOFF_SECS * u64::from(self.boot.as_ref().expect("video boot").tv_type.nominal_field_hz()),
        );
        self.sink
            .as_mut()
            .expect("video sink")
            .write_frame(&self.frame)
            .expect("write frame to ffmpeg");
        self.frame_hashes.push(self.last_src_hash);
        self.frames += 1;
    }

    fn drain_presented(&mut self) {
        while let Some(delivery) = fn64_abi::take_presented_post_vi_field() {
            let fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. } = delivery else {
                continue;
            };
            let (w, h) = (field.width(), field.height());
            let rgba = field.rgba8();
            if (w, h) == self.last_src_size && rgba == self.last_src.as_slice() {
                continue;
            }
            self.last_src_size = (w, h);
            self.last_src.clear();
            self.last_src.extend_from_slice(rgba);
            self.unique_presents += 1;
            self.last_src_hash = fnv1a_64(rgba) ^ (u64::from(w) << 32 | u64::from(h));
            self.frame_non_black = !is_uniform_rgba(rgba) && is_non_black(rgba);
            scale_to_output(rgba, w as usize, h as usize, &mut self.frame);
        }
    }

    fn sample_abi(&mut self) {
        let (gfx_tasks, audio_tasks) = fn64_abi::task_counts();
        let audio = fn64_abi::audio_output_stats();
        self.abi = AbiSample {
            gfx_tasks,
            audio_tasks,
            vi_interrupts: fn64_abi::device_trace_summary().vi_interrupts,
            ai_buffers: audio.ai_buffers,
            audio_nonzero_samples: audio.nonzero_samples,
        };
    }
}

fn sha256_file(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

static ARGS: OnceLock<Args> = OnceLock::new();
static RUN: Mutex<Option<Run>> = Mutex::new(None);
static CRASH_OWNER: AtomicBool = AtomicBool::new(false);
static CENSUS: OnceLock<fn64_diag::CensusFile> = OnceLock::new();

// The census is secondary evidence: failing to write it is reported and never
// replaces the capture or the guest's own outcome. It goes through the handle
// opened at arm time, serialized with the panic hook's write by CensusFile.
fn write_census() {
    let Some(census) = CENSUS.get() else { return };
    if let Err(e) = census.write_snapshot() {
        let _ = writeln!(std::io::stderr(), "[corpus-reel] diag-census.json write failed: {e}");
    }
}

fn write_outputs(run: &mut Run, args: &Args, crash: Option<CrashInfo>) -> std::io::Result<()> {
    let mut video_sha256 = None;
    if let Some(sink) = run.sink.take() {
        sink.finish()?;
        let silent = args.out_dir.join("video.silent.mp4");
        if run.frames > 0 {
            let tv_type = run.boot.as_ref().expect("video boot").tv_type;
            let pcm_path = args.out_dir.join("audio.s16le");
            let pcm: Vec<u8> = run
                .audio
                .render(run.frames, tv_type)
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect();
            std::fs::write(&pcm_path, pcm)?;
            let out = args.out_dir.join("video.mp4");
            let seconds = run.frames as f64 / f64::from(tv_type.nominal_field_hz());
            capture::mux_audio(&args.ffmpeg, &silent, &pcm_path, seconds, &out)?;
            let _ = std::fs::remove_file(&pcm_path);
            video_sha256 = sha256_file(&out);
        }
        let _ = std::fs::remove_file(&silent);
    }

    let last_field = run.frames.checked_sub(1);
    let pick = std::mem::take(&mut run.poster).pick();
    let (mut poster_field, mut poster_reason, mut poster_sha256) = (None, None, None);
    if let Some(p) = &pick {
        let path = args.out_dir.join("poster.png");
        capture::write_png(&args.ffmpeg, &p.rgba, &path)?;
        poster_field = Some(p.field);
        poster_reason = Some(p.reason);
        poster_sha256 = sha256_file(&path);
    }

    let hashes: Vec<String> = run.frame_hashes.iter().map(|h| format!("{h:016x}")).collect();
    std::fs::write(
        args.out_dir.join("frame-hashes.json"),
        serde_json::to_vec(&hashes).map_err(std::io::Error::other)?,
    )?;

    let record = Record {
        schema: SCHEMA,
        cart_id: run.boot.as_ref().map(|b| b.cart_id.clone()),
        rom_sha256: run.boot.as_ref().map(|b| b.rom_sha256_hex.clone()),
        save_type: run.boot.as_ref().map(|b| b.save_type.clone()),
        target_fields: args.fields,
        vi_fields: run.vi_fields,
        vi_interrupts: run.abi.vi_interrupts,
        frames_captured: run.frames,
        unique_presents: run.unique_presents,
        non_black_frames: run.non_black_frames,
        first_non_black_field: run.first_non_black,
        last_non_black_field: run.last_non_black,
        poster_field,
        poster_reason,
        gfx_tasks: run.abi.gfx_tasks,
        audio_tasks: run.abi.audio_tasks,
        ai_buffers: run.abi.ai_buffers,
        audio_nonzero_samples: run.abi.audio_nonzero_samples,
        guest_audio_seconds: run.audio.guest_seconds(),
        out_width: OUT_WIDTH,
        out_height: OUT_HEIGHT,
        fps: run.boot.as_ref().map_or(0, |info| u64::from(info.tv_type.nominal_field_hz())),
        audio_rate_hz: AUDIO_OUT_RATE_HZ,
        video_sha256,
        poster_sha256,
        timed_out: run.timed_out,
        cap_kind: run.cap_kind,
        cap_secs: args.timeout_secs,
        emulation_secs_used: run.budget_used_secs,
        last_frame_before_crash: crash.as_ref().and(last_field),
        crash,
        input: InputRecord {
            name: run.script.name.clone(),
            sha256: run.script.sha256_hex.clone(),
            nonneutral_fields: run.script.nonneutral_fields_within(run.vi_fields),
            first_nonneutral_field: run.script.first_nonneutral_field(),
        },
        wall_secs: run.started.elapsed().as_secs_f64(),
    };
    std::fs::write(
        args.out_dir.join("capture.json"),
        serde_json::to_vec_pretty(&record).map_err(std::io::Error::other)?,
    )
}

/// Closes the interleaving where a panic's unwind drops a guard that panics
/// again ("panic in a destructor during cleanup"), which aborts the process
/// before any output is written. The hook runs before unwinding starts, so it
/// writes the outputs and exits itself. It runs on the panicking thread, so it
/// only touches `RUN` (never held across emulation) and cached ABI counters.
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
        // `eprintln!` itself panics on a closed pipe, and a panic inside a hook aborts.
        let _ = writeln!(std::io::stderr(), "[corpus-reel] panic at {location}: {message}");
        let Some(args) = ARGS.get() else { return };
        // Exact interleaving closed: thread A panics and is finalizing (ffmpeg
        // running) while thread B panics too. B returning from the hook would
        // unwind into the destructor double-panic abort and kill A mid-write, so
        // every later panicking thread parks until A exits the process.
        if CRASH_OWNER.swap(true, Ordering::SeqCst) {
            loop {
                std::thread::park();
            }
        }
        if args.diag_census {
            let file = info.location().map_or_else(String::new, |l| fn64_diag::normalize_location(l.file()));
            fn64_diag::hit_with(fn64_diag::Kind::Refusal, "panic", || {
                format!("{file}: {}", fn64_diag::normalize_message(&message))
            });
            write_census();
        }
        let guard = RUN.try_lock();
        let wrote = match guard {
            Ok(mut slot) => slot.as_mut().map(|run| {
                let crash = CrashInfo {
                    phase: if run.boot.is_some() { "run" } else { "boot" },
                    location: location.clone(),
                    message: message.clone(),
                    field: run.vi_fields,
                };
                write_outputs(run, args, Some(crash))
            }),
            Err(_) => None,
        };
        match wrote {
            Some(Ok(())) => std::process::exit(3),
            Some(Err(e)) => {
                let _ = writeln!(std::io::stderr(), "[corpus-reel] finalize after panic failed: {e}");
                std::process::exit(4)
            }
            None => {
                let minimal = serde_json::json!({
                    "schema": SCHEMA,
                    "crash": {"phase": "run", "location": location, "message": message, "field": null},
                });
                let _ = std::fs::write(args.out_dir.join("capture.json"), minimal.to_string());
                std::process::exit(3)
            }
        }
    }));
}

fn with_run<T>(f: impl FnOnce(&mut Run) -> T) -> T {
    let mut slot = RUN.lock().unwrap_or_else(|e| e.into_inner());
    f(slot.as_mut().expect("run state installed"))
}

fn main() {
    let args = parse_args();
    std::fs::create_dir_all(&args.out_dir).expect("create out dir");
    let script_text = match &args.input {
        Some(path) => std::fs::read_to_string(path).expect("read input script"),
        None => include_str!("../input/attract.toml").to_string(),
    };
    let script = InputScript::parse(&script_text).unwrap_or_else(|e| panic!("{e}"));
    let audio = AudioCapture::default();
    *RUN.lock().unwrap() = Some(Run {
        script: script.clone(),
        started: Instant::now(),
        sink: None,
        poster: PosterTracker::default(),
        audio: audio.clone(),
        boot: None,
        abi: AbiSample::default(),
        frame: vec![0u8; OUT_WIDTH * OUT_HEIGHT * 4],
        frame_non_black: false,
        frames: 0,
        vi_fields: 0,
        unique_presents: 0,
        non_black_frames: 0,
        first_non_black: None,
        last_non_black: None,
        last_src: Vec::new(),
        last_src_size: (0, 0),
        last_src_hash: 0,
        frame_hashes: Vec::new(),
        timed_out: false,
        cap_kind: "process_cpu",
        budget_used_secs: 0.0,
    });
    ARGS.set(args.clone()).ok().expect("args set once");
    if args.diag_census {
        let census = fn64_diag::CensusFile::at_path(&args.out_dir.join("diag-census.json"));
        if CENSUS.set(census).is_err() {
            panic!("diag census opened twice");
        }
        fn64_diag::redact(&args.rom.to_string_lossy());
        fn64_diag::arm();
    }
    install_panic_hook();

    let info = boot::boot(&args.rom, args.save_type, audio.backend());
    let silent = args.out_dir.join("video.silent.mp4");
    with_run(|run| {
        let tv_type = info.tv_type;
        run.boot = Some(info);
        run.sink = Some(VideoSink::spawn(&args.ffmpeg, &silent, tv_type).expect("spawn ffmpeg"));
    });

    let budget = Budget::new();
    let deadline = args.timeout_secs as f64;
    with_run(|run| run.cap_kind = budget.kind());
    let mut drain = fn64_boot_harness::GuestDrain::default();
    let mut applied = PadState::NEUTRAL;
    fn64_abi::set_controller_state(0, 0, 0, 0);
    let mut vi_fields = 0u64;

    while vi_fields < args.fields {
        if budget.used_secs() >= deadline {
            with_run(|run| run.timed_out = true);
            break;
        }
        let pad = script.pad_at(vi_fields);
        if pad != applied {
            fn64_abi::set_controller_state(0, pad.buttons, pad.stick_x, pad.stick_y);
            applied = pad;
        }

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
            let next_priority = fn64_abi::next_runnable_priority();
            let guest_thread_started = fn64_abi::has_started_guest_thread();
            match drain.before_step(next_priority, guest_thread_started) {
                fn64_boot_harness::DrainDecision::Step => {
                    assert!(fn64_abi::run_one_step());
                    drain.record_step(
                        next_priority.expect("runnable priority"),
                        guest_thread_started,
                    );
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
        if over_budget {
            with_run(|run| run.timed_out = true);
            break;
        }
        let delta = fn64_abi::device_trace_summary()
            .vi_interrupts
            .saturating_sub(start_vi)
            .max(1)
            .min(args.fields - vi_fields);
        with_run(|run| {
            run.sample_abi();
            run.budget_used_secs = budget.used_secs();
            run.drain_presented();
            for _ in 0..delta {
                run.emit_frame();
            }
            run.vi_fields += delta;
        });
        vi_fields += delta;
        if vi_fields.is_multiple_of(300) {
            eprintln!("[corpus-reel] field {vi_fields} emulation {:.1}s", budget.used_secs());
        }
    }

    with_run(|run| write_outputs(run, &args, None)).expect("write outputs");
    let _ = fn64_abi::prepare_process_exit();
    // After the render worker is joined: a worker panic before this point
    // exits through the hook's census write, so this snapshot is the last
    // writer and sees every worker hit.
    write_census();
}
