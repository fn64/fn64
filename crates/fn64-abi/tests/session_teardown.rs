//! Stage 8a multi-session sequential in-process boot, teardown, and reset tests.
//!
//! Proves that a host process can launch Title A, tear down cleanly via
//! `fn64_abi::teardown_and_reset_session()`, boot Title B, and reboot Title A /
//! Title B in the same OS process (on both the same OS thread and sequential
//! dedicated emulation threads) with:
//! - zero leaked OS threads (measured via OS process thread count plus explicit
//!   backend worker join flags);
//! - reclaimed suspended `extern "C"` coroutine stacks (no forced unwind abort
//!   across foreign FFI boundaries);
//! - fully reset TLS slots, backends, audio streams, and runtime/host state; and
//! - byte-identical second-boot `SimulationStateDigest` values matching both
//!   prior in-process boots and a cold single-title OS process.

use std::cell::Cell;
use std::num::NonZeroUsize;
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

use fn64_abi::{
    advance_virtual_time, ai_status_stats, audio_priority_vi_join_skips, boot_thread0,
    concurrent_vi_presentations, configure_leo_disk, configure_tv_type, fn64_c_mmio_write_w,
    host_evidence_snapshot, last_audio_error, last_render_error, load_rom, next_device_deadline,
    osAiSetFrequency_recomp, osAiSetNextBuffer_recomp, osContGetReadData_recomp, osContInit_recomp,
    osContStartReadData_recomp, osCreateMesgQueue_recomp, osCreateThread_recomp,
    osInitialize_recomp, osRecvMesg_recomp, osSendMesg_recomp, osSetEventMesg_recomp,
    osSetIntMask_recomp, osSetTimer_recomp, osStartThread_recomp, osViSetMode_recomp,
    osViSwapBuffer_recomp, prepare_process_exit, rdp_deadline_stall_stats, register_section,
    retrace_cadence, run_one_step, set_audio_backend, set_cart_rom_handle_vram, set_cartridge_save,
    set_debug_hardware, set_flash_handle_vram, set_raw_dpc_session, set_render_backend,
    set_render_batch_observation_enabled, set_raw_dpc_visual_checkpoint_observation_enabled,
    set_section_loaded, set_threaded_render_backend, sim_time, simulation_state_digest,
    teardown_and_reset_session, AuthoritativeControllerInput, CartridgeSaveType,
    ControllerReadOverride, DebugHardware, LeoDiskConfig, RecompContext, RecompFunc,
    SimulationStateDigest,
};
use fn64_audio::{AudioBackend, AudioConfig, AudioError, GuestPcm16, GuestSampleRateHz, HostFrameCount};
use fn64_render::{RenderBackend, RenderConfig};
use fn64_render_wgpu::WgpuBackend;
use fn64_runtime::{
    arm_unsupported_events, bounded_input_loopback, rdram::DEFAULT_RDRAM_SIZE,
    unsupported_events_armed, ContInput, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
    InMemorySaveStorage, InputBundle, NetplaySessionId, RdramAddr, RdramView, RdramViewMut,
    SessionTeardownSummary, TvType,
};

const CHILD_ENV: &str = "FN64_SESSION_TEARDOWN_CHILD";
const MODE_FRESH_B: &str = "fresh-b";
const MODE_AB_AB: &str = "ab-ab";
const MODE_STRESS_RECLAIM: &str = "stress-reclaim";
const MODE_INFLIGHT_RENDER: &str = "inflight-render";
const MODE_AFTER_PROCESS_EXIT: &str = "after-process-exit";
const MODE_PANIC_MID_TEARDOWN: &str = "panic-mid-teardown";

const OS_EVENT_SI: u32 = 5;
const OS_EVENT_AI: u32 = 6;
const OS_EVENT_VI: u32 = fn64_runtime::executor::OS_EVENT_VI;
const OS_EVENT_DP: u32 = 9;
const OS_MESG_BLOCK: u64 = 1;

const SESSION_A: NetplaySessionId = NetplaySessionId::from_bytes(*b"FN64STAGE8ATITLA");
const SESSION_B: NetplaySessionId = NetplaySessionId::from_bytes(*b"FN64STAGE8ATITLB");

// Guest RDRAM layout (disjoint, 16-byte aligned).
const SI_QUEUE_ADDR: u32 = 0x0000_1000;
const SI_BUF_ADDR: u32 = 0x0000_1100;
const DP_QUEUE_ADDR: u32 = 0x0000_1200;
const DP_BUF_ADDR: u32 = 0x0000_1300;
const VI_QUEUE_ADDR: u32 = 0x0000_1400;
const VI_BUF_ADDR: u32 = 0x0000_1500;
const AI_QUEUE_ADDR: u32 = 0x0000_1600;
const AI_BUF_ADDR: u32 = 0x0000_1700;
const WORKER_QUEUE_ADDR: u32 = 0x0000_1780;
const WORKER_BUF_ADDR: u32 = 0x0000_17C0;
const TIMER_QUEUE_ADDR: u32 = 0x0000_1800;
const TIMER_BUF_ADDR: u32 = 0x0000_1840;
const TIMER_STRUCT_ADDR: u32 = 0x0000_1880;
const PARK_QUEUE_ADDR: u32 = 0x0000_18C0;
const PARK_BUF_ADDR: u32 = 0x0000_18E0;
const CONT_STATUS_ADDR: u32 = 0x0000_1900;
const CONT_BITPATTERN_ADDR: u32 = 0x0000_1980;
const CONT_PAD_ADDR: u32 = 0x0000_1A00;
const VI_MODE_ADDR: u32 = 0x0000_1B00;
const WORKER1_THREAD_ADDR: u32 = 0x0000_1C00;
const WORKER2_THREAD_ADDR: u32 = 0x0000_1D00;
const WORKER1_STACK_TOP: u32 = 0x0000_2800;
const WORKER2_STACK_TOP: u32 = 0x0000_2C00;
const CREATE_STACK_FRAME: u32 = 0x0000_2E00;
const SIM_STATE_ADDR: u32 = 0x0000_3000;
const DPC_CMD_ADDR: u32 = 0x0000_4000;
const AUDIO_PCM_ADDR: u32 = 0x0000_8000;
const AUDIO_PCM_BYTES: u32 = 256;

const FB_WIDTH: u32 = 32;
const FB_HEIGHT: u32 = 16;
const FB_ADDR_A: u32 = 0x0010_0000;
const FB_ADDR_B: u32 = 0x0010_4000;

const WORKER_ENTRY_VRAM: u32 = 0x8030_0000;

const RDP_FULL_SYNC: u8 = 0x29;
const RDP_SET_SCISSOR: u8 = 0x2D;
const RDP_SET_OTHER_MODE: u8 = 0x2F;
const RDP_FILL_RECTANGLE: u8 = 0x36;
const RDP_SET_FILL_COLOR: u8 = 0x37;
const RDP_SET_COLOR_IMAGE: u8 = 0x3F;

const DPC_START_REG: u64 = 0xA410_0000;
const DPC_END_REG: u64 = 0xA410_0004;

#[derive(Clone, Copy)]
struct TitleSpec {
    session: NetplaySessionId,
    tv_type: TvType,
    save_type: CartridgeSaveType,
    rom_seed: u8,
    fill_base: u16,
    polls: u64,
    worker_threads: u32,
    audio_rate: u32,
}

const TITLE_A: TitleSpec = TitleSpec {
    session: SESSION_A,
    tv_type: TvType::Pal,
    save_type: CartridgeSaveType::FlashRam,
    rom_seed: 0xA5,
    fill_base: 0xF801, // red RGBA5551
    polls: 4,
    worker_threads: 1,
    audio_rate: 32_000,
};

const TITLE_B: TitleSpec = TitleSpec {
    session: SESSION_B,
    tv_type: TvType::Ntsc,
    save_type: CartridgeSaveType::SramBanked,
    rom_seed: 0x3C,
    fill_base: 0x07C1, // green RGBA5551
    polls: 5,
    worker_threads: 2,
    audio_rate: 22_050,
};

thread_local! {
    static ACTIVE_SPEC: Cell<Option<TitleSpec>> = const { Cell::new(None) };
    static GUEST_FRAMES_DONE: Cell<u64> = const { Cell::new(0) };
    static WORKER_MSGS_HANDLED: Cell<u64> = const { Cell::new(0) };
}

fn kseg0(offset: u32) -> u64 {
    0xFFFF_FFFF_8000_0000 | u64::from(offset)
}

fn ctx_zeroed() -> RecompContext {
    // SAFETY: RecompContext is a plain repr(C) register file where all-zero bits
    // are valid.
    unsafe { std::mem::zeroed() }
}

fn ports_for(spec: TitleSpec) -> ControllerPortSet {
    if spec.session == SESSION_A {
        ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2])
    } else {
        ControllerPortSet::from_ports([
            ControllerPort::PORT_1,
            ControllerPort::PORT_2,
            ControllerPort::PORT_3,
        ])
    }
}

fn scripted_bundle(spec: TitleSpec, poll: u64) -> InputBundle {
    let seed = u16::from(spec.rom_seed);
    InputBundle::try_new(
        spec.session,
        ControllerPollOrdinal::new(poll),
        ports_for(spec).iter().map(|port| {
            let lane = port.wire_index();
            let input = ContInput {
                button: (((poll as u16) + 1) << 2) ^ (u16::from(lane) << 10) ^ seed,
                stick_x: ((poll as i8).wrapping_mul(13)).wrapping_add((lane as i8) * 7),
                stick_y: ((poll as i8).wrapping_mul(-11)).wrapping_sub((lane as i8) * 5),
            };
            (port, input)
        }),
    )
    .expect("valid scripted input bundle")
}

/// Exact OS thread count of the current process.
#[cfg(target_os = "macos")]
fn os_thread_count() -> usize {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let expected = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast::<libc::c_void>(),
            expected,
        )
    };
    assert_eq!(ret, expected, "proc_pidinfo(PROC_PIDTASKINFO) failed");
    usize::try_from(info.pti_threadnum).expect("negative macOS thread count")
}

/// Process virtual address space size in bytes (macOS `proc_taskinfo`), used to
/// prove repeated `corosensei` 8 MiB stack reclamation genuinely unmaps virtual
/// memory rather than merely incrementing a counter.
#[cfg(target_os = "macos")]
fn os_virtual_size_bytes() -> u64 {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let expected = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast::<libc::c_void>(),
            expected,
        )
    };
    assert_eq!(ret, expected, "proc_pidinfo(PROC_PIDTASKINFO) failed");
    info.pti_virtual_size
}

#[cfg(target_os = "linux")]
fn os_thread_count() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .count()
}

/// Exact OS thread count of the current process, by Toolhelp thread snapshot.
#[cfg(windows)]
fn os_thread_count() -> usize {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD,
                THREADENTRY32,
            },
            Threading::GetCurrentProcessId,
        },
    };

    // SAFETY: the snapshot handle is checked, closed exactly once, and the
    // entry structure is initialized with its size as the API requires.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        assert_ne!(snapshot, INVALID_HANDLE_VALUE, "Toolhelp thread snapshot failed");
        let pid = GetCurrentProcessId();
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut count = 0usize;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                count += 1;
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        count
    }
}

#[cfg(target_os = "macos")]
fn os_thread_names() -> Vec<String> {
    const PROC_PIDLISTTHREADS: libc::c_int = 6;
    let mut tids = [0u64; 128];
    let buf_bytes = std::mem::size_of_val(&tids) as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            PROC_PIDLISTTHREADS,
            0,
            tids.as_mut_ptr().cast::<libc::c_void>(),
            buf_bytes,
        )
    };
    if ret <= 0 {
        return Vec::new();
    }
    let count = (ret as usize) / std::mem::size_of::<u64>();
    let mut names = Vec::with_capacity(count);
    for &tid in &tids[..count] {
        let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::proc_threadinfo>() as libc::c_int;
        let r = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTHREADINFO,
                tid,
                (&mut info as *mut libc::proc_threadinfo).cast::<libc::c_void>(),
                sz,
            )
        };
        if r == sz {
            let bytes: Vec<u8> = info
                .pth_name
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect();
            names.push(format!("{tid:#x}:{}", String::from_utf8_lossy(&bytes)));
        } else {
            names.push(format!("{tid:#x}:<unknown>"));
        }
    }
    names
}

#[cfg(not(target_os = "macos"))]
fn os_thread_names() -> Vec<String> {
    Vec::new()
}

/// Wait briefly for OS kernel thread accounting (e.g. XNU Mach port teardown)
/// to reflect an already-joined thread, failing loudly if threads remain leaked.
fn assert_os_thread_count_returns_to(expected: usize, label: &str) {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let current = os_thread_count();
        if current == expected {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "{label}: OS thread leak detected (expected {expected}, observed {current}, leaked={}, threads={:?})",
                current.saturating_sub(expected),
                os_thread_names(),
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Real threaded `AudioBackend` spawning an OS thread (`fn64-test-audio`) that
/// drains queued samples until `Drop` shuts down and joins it.
struct ThreadedTestAudioBackend {
    tx: Option<mpsc::Sender<Vec<i16>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    worker_exited: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

impl ThreadedTestAudioBackend {
    fn new(
        samples_received: Arc<AtomicU64>,
        worker_exited: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<Vec<i16>>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
        let exited = Arc::clone(&worker_exited);
        let worker = std::thread::Builder::new()
            .name("fn64-test-audio".to_string())
            .spawn(move || {
                let _ = ready_tx.send(());
                while let Ok(chunk) = rx.recv() {
                    samples_received.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }
                exited.store(true, Ordering::SeqCst);
            })
            .expect("spawn fn64-test-audio worker");
        ready_rx.recv().expect("audio worker started");
        Self {
            tx: Some(tx),
            worker: Some(worker),
            worker_exited,
            dropped,
        }
    }
}

impl AudioBackend for ThreadedTestAudioBackend {
    fn create(&mut self, _cfg: &AudioConfig) -> Result<(), AudioError> {
        Ok(())
    }

    fn queue_samples(&mut self, samples: GuestPcm16<'_>) -> Result<(), AudioError> {
        let _ = self
            .tx
            .as_ref()
            .expect("audio backend still live")
            .send(samples.samples().to_vec());
        Ok(())
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        Ok(HostFrameCount::new(0))
    }

    fn set_frequency(&mut self, _hz: GuestSampleRateHz) {}
}

impl Drop for ThreadedTestAudioBackend {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            worker.join().expect("join fn64-test-audio worker");
        }
        assert!(
            self.worker_exited.load(Ordering::SeqCst),
            "audio worker did not mark clean exit"
        );
        self.dropped.store(true, Ordering::SeqCst);
    }
}

fn write_word_be(rdram: *mut u8, offset: u32, word: u32) {
    let bytes = unsafe { std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE) };
    RdramViewMut::from_storage(bytes).write_u32(RdramAddr::from_offset(offset), word);
}

fn write_native_word(rdram: *mut u8, offset: u32, word: u32) {
    let bytes = word.to_ne_bytes();
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), rdram.add(offset as usize), 4);
    }
}

fn read_word_be(rdram: *mut u8, offset: u32) -> u32 {
    let bytes = unsafe { std::slice::from_raw_parts(rdram, DEFAULT_RDRAM_SIZE) };
    RdramView::from_storage(bytes).read_u32(RdramAddr::from_offset(offset))
}

fn push_rdp_cmd(rdram: *mut u8, cursor: &mut u32, hi: u32, lo: u32) {
    write_word_be(rdram, *cursor, hi);
    write_word_be(rdram, *cursor + 4, lo);
    *cursor += 8;
}

unsafe fn submit_fill_dpc(rdram: *mut u8, fb_addr: u32, fill_color_rgba16: u16) {
    let mut cursor = DPC_CMD_ADDR;
    let packed_fill = (u32::from(fill_color_rgba16) << 16) | u32::from(fill_color_rgba16);
    push_rdp_cmd(
        rdram,
        &mut cursor,
        (u32::from(RDP_SET_COLOR_IMAGE) << 24) | (2 << 19) | (FB_WIDTH - 1),
        fb_addr,
    );
    push_rdp_cmd(
        rdram,
        &mut cursor,
        u32::from(RDP_SET_SCISSOR) << 24,
        ((FB_WIDTH << 2) << 12) | (FB_HEIGHT << 2),
    );
    push_rdp_cmd(
        rdram,
        &mut cursor,
        (u32::from(RDP_SET_OTHER_MODE) << 24) | (3 << 20),
        0,
    );
    push_rdp_cmd(
        rdram,
        &mut cursor,
        u32::from(RDP_SET_FILL_COLOR) << 24,
        packed_fill,
    );
    push_rdp_cmd(
        rdram,
        &mut cursor,
        (u32::from(RDP_FILL_RECTANGLE) << 24) | (((FB_WIDTH - 1) << 2) << 12) | ((FB_HEIGHT - 1) << 2),
        0,
    );
    push_rdp_cmd(rdram, &mut cursor, u32::from(RDP_FULL_SYNC) << 24, 0);

    fn64_c_mmio_write_w(DPC_START_REG, DPC_CMD_ADDR);
    fn64_c_mmio_write_w(DPC_END_REG, cursor);
}

unsafe extern "C" fn worker_thread_entry(rdram: *mut u8, _ctx: *mut RecompContext) {
    loop {
        let mut recv = ctx_zeroed();
        recv.r4 = kseg0(WORKER_QUEUE_ADDR);
        recv.r5 = 0;
        recv.r6 = OS_MESG_BLOCK;
        unsafe { osRecvMesg_recomp(rdram, &mut recv) };
        WORKER_MSGS_HANDLED.with(|c| c.set(c.get() + 1));
    }
}

unsafe extern "C" fn synthetic_title_entry(rdram: *mut u8, _ctx: *mut RecompContext) {
    let spec = ACTIVE_SPEC.with(Cell::get).expect("ACTIVE_SPEC set");

    let mut ctx = ctx_zeroed();
    unsafe { osInitialize_recomp(rdram, &mut ctx) };

    let mut mask_ctx = ctx_zeroed();
    mask_ctx.r4 = 0x003F_FF01;
    unsafe { osSetIntMask_recomp(rdram, &mut mask_ctx) };

    for (queue, buf) in [
        (SI_QUEUE_ADDR, SI_BUF_ADDR),
        (DP_QUEUE_ADDR, DP_BUF_ADDR),
        (VI_QUEUE_ADDR, VI_BUF_ADDR),
        (AI_QUEUE_ADDR, AI_BUF_ADDR),
        (WORKER_QUEUE_ADDR, WORKER_BUF_ADDR),
        (TIMER_QUEUE_ADDR, TIMER_BUF_ADDR),
        (PARK_QUEUE_ADDR, PARK_BUF_ADDR),
    ] {
        let mut q = ctx_zeroed();
        q.r4 = kseg0(queue);
        q.r5 = kseg0(buf);
        q.r6 = 4;
        unsafe { osCreateMesgQueue_recomp(rdram, &mut q) };
    }

    for (event, queue, msg) in [
        (OS_EVENT_SI, SI_QUEUE_ADDR, 0x51),
        (OS_EVENT_DP, DP_QUEUE_ADDR, 0xD9),
        (OS_EVENT_VI, VI_QUEUE_ADDR, 0x71),
        (OS_EVENT_AI, AI_QUEUE_ADDR, 0xA1),
    ] {
        let mut ev = ctx_zeroed();
        ev.r4 = u64::from(event);
        ev.r5 = kseg0(queue);
        ev.r6 = msg;
        unsafe { osSetEventMesg_recomp(rdram, &mut ev) };
    }

    // Spawn `spec.worker_threads` persistent guest OSThreads via osCreateThread
    // so they remain suspended inside `extern "C" osRecvMesg_recomp` at teardown.
    let worker_configs = [
        (WORKER1_THREAD_ADDR, 10u64, WORKER1_STACK_TOP, 8u32),
        (WORKER2_THREAD_ADDR, 11u64, WORKER2_STACK_TOP, 7u32),
    ];
    for &(handle_addr, os_id, stack_top, pri) in
        worker_configs.iter().take(spec.worker_threads as usize)
    {
        write_native_word(rdram, CREATE_STACK_FRAME + 0x10, 0x8000_0000 | stack_top);
        write_native_word(rdram, CREATE_STACK_FRAME + 0x14, pri);
        let mut create = ctx_zeroed();
        create.r4 = kseg0(handle_addr);
        create.r5 = os_id;
        create.r6 = u64::from(WORKER_ENTRY_VRAM);
        create.r7 = os_id;
        create.r29 = kseg0(CREATE_STACK_FRAME);
        unsafe { osCreateThread_recomp(rdram, &mut create) };

        let mut start = ctx_zeroed();
        start.r4 = kseg0(handle_addr);
        unsafe { osStartThread_recomp(rdram, &mut start) };
    }

    // Arm one libultra timer so TimerWheel state is non-empty too.
    write_native_word(rdram, CREATE_STACK_FRAME + 0x10, 0);
    write_native_word(rdram, CREATE_STACK_FRAME + 0x14, 0);
    write_native_word(rdram, CREATE_STACK_FRAME + 0x18, 0x8000_0000 | TIMER_QUEUE_ADDR);
    write_native_word(rdram, CREATE_STACK_FRAME + 0x1C, 0x71E0);
    let mut timer = ctx_zeroed();
    timer.r4 = kseg0(TIMER_STRUCT_ADDR);
    timer.r6 = 0;
    timer.r7 = 50_000;
    timer.r29 = kseg0(CREATE_STACK_FRAME);
    unsafe { osSetTimer_recomp(rdram, &mut timer) };

    // Configure complete OSViMode (32x16 RGBA16, matching NTSC/PAL v_sync) and AI frequency.
    let v_sync = match spec.tv_type {
        TvType::Pal => 0x0000_0271,
        TvType::Ntsc | TvType::Mpal => 0x0000_020D,
    };
    let vi_words: [(u32, u32); 15] = [
        (0x00, 2),
        (0x04, 0x0000_320E),
        (0x08, FB_WIDTH),
        (0x0C, 0x03E5_2239),
        (0x10, v_sync),
        (0x14, 0x0000_0C15),
        (0x18, 0x0C15_0C15),
        (0x1C, 0x006C_02EC),
        (0x20, 0x0000_0200),
        (0x24, 0x0000_0000),
        (0x28, FB_WIDTH * 2),
        (0x2C, 0x0000_0400),
        (0x30, 0x0025_01FF),
        (0x34, 0x000E_0204),
        (0x38, 0x0000_0200),
    ];
    for (off, val) in vi_words {
        write_word_be(rdram, VI_MODE_ADDR + off, val);
    }
    let mut vi_mode = ctx_zeroed();
    vi_mode.r4 = kseg0(VI_MODE_ADDR);
    unsafe { osViSetMode_recomp(rdram, &mut vi_mode) };

    let mut ai_freq = ctx_zeroed();
    ai_freq.r4 = u64::from(spec.audio_rate);
    unsafe { osAiSetFrequency_recomp(rdram, &mut ai_freq) };

    // Initialize controllers (1st SI transaction).
    let mut cont_init = ctx_zeroed();
    cont_init.r4 = kseg0(SI_QUEUE_ADDR);
    cont_init.r5 = kseg0(CONT_BITPATTERN_ADDR);
    cont_init.r6 = kseg0(CONT_STATUS_ADDR);
    unsafe { osContInit_recomp(rdram, &mut cont_init) };

    let mut state_accum: u32 = u32::from(spec.rom_seed) << 24 | 0x005A_A501;

    for frame in 0..spec.polls {
        let mut start_read = ctx_zeroed();
        start_read.r4 = kseg0(SI_QUEUE_ADDR);
        unsafe { osContStartReadData_recomp(rdram, &mut start_read) };

        let mut wait_si = ctx_zeroed();
        wait_si.r4 = kseg0(SI_QUEUE_ADDR);
        wait_si.r5 = 0;
        wait_si.r6 = OS_MESG_BLOCK;
        unsafe { osRecvMesg_recomp(rdram, &mut wait_si) };

        let mut get_read = ctx_zeroed();
        get_read.r4 = kseg0(CONT_PAD_ADDR);
        unsafe { osContGetReadData_recomp(rdram, &mut get_read) };

        let pad0 = read_word_be(rdram, CONT_PAD_ADDR);
        let pad1 = read_word_be(rdram, CONT_PAD_ADDR + 8);
        state_accum = state_accum
            .rotate_left(5)
            .wrapping_add(pad0 ^ pad1.rotate_right(3) ^ (frame as u32));
        write_word_be(rdram, SIM_STATE_ADDR + (frame as u32) * 4, state_accum);

        // Wake a worker thread so it runs and parks back on WORKER_QUEUE_ADDR.
        let mut wake = ctx_zeroed();
        wake.r4 = kseg0(WORKER_QUEUE_ADDR);
        wake.r5 = u64::from(state_accum);
        wake.r6 = OS_MESG_BLOCK;
        unsafe { osSendMesg_recomp(rdram, &mut wake) };

        // Queue deterministic PCM audio buffer.
        for i in 0..(AUDIO_PCM_BYTES / 4) {
            let sample_word = state_accum.wrapping_add(i.wrapping_mul(0x0101_0001));
            write_word_be(rdram, AUDIO_PCM_ADDR + i * 4, sample_word);
        }
        let mut ai_buf = ctx_zeroed();
        ai_buf.r4 = kseg0(AUDIO_PCM_ADDR);
        ai_buf.r5 = u64::from(AUDIO_PCM_BYTES);
        unsafe { osAiSetNextBuffer_recomp(rdram, &mut ai_buf) };

        // Submit raw DPC fill + wait for DP FullSync.
        let fb_addr = if frame % 2 == 0 { FB_ADDR_A } else { FB_ADDR_B };
        let fill_color = spec.fill_base.wrapping_add((frame as u16) << 6);
        unsafe { submit_fill_dpc(rdram, fb_addr, fill_color) };

        let mut wait_dp = ctx_zeroed();
        wait_dp.r4 = kseg0(DP_QUEUE_ADDR);
        wait_dp.r5 = 0;
        wait_dp.r6 = OS_MESG_BLOCK;
        unsafe { osRecvMesg_recomp(rdram, &mut wait_dp) };

        // Swap framebuffer and wait for VI retrace.
        let mut swap = ctx_zeroed();
        swap.r4 = kseg0(fb_addr);
        unsafe { osViSwapBuffer_recomp(rdram, &mut swap) };

        let mut wait_vi = ctx_zeroed();
        wait_vi.r4 = kseg0(VI_QUEUE_ADDR);
        wait_vi.r5 = 0;
        wait_vi.r6 = OS_MESG_BLOCK;
        unsafe { osRecvMesg_recomp(rdram, &mut wait_vi) };

        GUEST_FRAMES_DONE.with(|c| c.set(frame + 1));
    }

    // Park thread 0 inside `extern "C" osRecvMesg_recomp` on an empty queue so
    // teardown must reclaim thread 0's suspended stack too (not just the workers).
    let mut final_park = ctx_zeroed();
    final_park.r4 = kseg0(PARK_QUEUE_ADDR);
    final_park.r5 = 0;
    final_park.r6 = OS_MESG_BLOCK;
    unsafe { osRecvMesg_recomp(rdram, &mut final_park) };
}

fn run_single_title_session(
    spec: TitleSpec,
    baseline_threads: usize,
    label: &str,
) -> SimulationStateDigest {
    let mut rom = vec![0u8; 0x1000];
    for (i, byte) in rom.iter_mut().enumerate() {
        *byte = spec.rom_seed.wrapping_add(i as u8);
    }

    load_rom(rom);
    configure_tv_type(spec.tv_type);
    set_cartridge_save(
        spec.save_type,
        Box::new(InMemorySaveStorage::new(spec.save_type.byte_len())),
    );
    set_cart_rom_handle_vram(0x8000_0400);
    set_flash_handle_vram(0x8000_0500);
    configure_leo_disk(LeoDiskConfig {
        handle_vram: 0x8000_0600,
        latency: 3,
        page_size: 4,
        release: 2,
        pulse_width: 5,
    });
    set_debug_hardware(DebugHardware::Kmc);

    let worker_fn: RecompFunc = worker_thread_entry;
    let sec_idx = unsafe { register_section(0, WORKER_ENTRY_VRAM, 0x10, &[(0x0, 4, worker_fn)]) };
    set_section_loaded(sec_idx);

    set_render_batch_observation_enabled(true);
    set_raw_dpc_visual_checkpoint_observation_enabled(true);
    arm_unsupported_events(None).expect("arm unsupported events");

    let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
    // Pure-Rust `WgpuBackend` raw-DPC coordinator (without `create()` so macOS
    // Metal/libdispatch does not lazily spin up process-global GCD workqueue
    // threads that XNU keeps alive until process exit). Still drives the full
    // `RawDpcAbiSession` + `ThreadedRenderBackend` (`fn64-rdp`) +
    // `ConcurrentViPresenter` pipeline.
    let (mut backend, session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend.resize(FB_WIDTH, FB_HEIGHT);
    set_threaded_render_backend(Box::new(backend), rdram.len());
    set_raw_dpc_session(session);

    let audio_samples = Arc::new(AtomicU64::new(0));
    let audio_worker_exited = Arc::new(AtomicBool::new(false));
    let audio_dropped = Arc::new(AtomicBool::new(false));
    set_audio_backend(
        Box::new(ThreadedTestAudioBackend::new(
            Arc::clone(&audio_samples),
            Arc::clone(&audio_worker_exited),
            Arc::clone(&audio_dropped),
        )),
        rdram.len(),
    );

    // Prove our OS thread counter genuinely observes both newly spawned workers
    // (`fn64-rdp` and `fn64-test-audio`).
    let live_threads = os_thread_count();
    assert!(
        live_threads >= baseline_threads + 2,
        "{label}: expected at least 2 live session worker threads above baseline {baseline_threads}, observed {live_threads}"
    );

    let (ingress, source) = bounded_input_loopback(
        spec.session,
        ports_for(spec),
        NonZeroUsize::new(16).unwrap(),
        ControllerPollOrdinal::new(0),
    )
    .unwrap();
    for poll in 0..spec.polls {
        ingress.try_submit(scripted_bundle(spec, poll)).unwrap();
    }
    let input_guard = AuthoritativeControllerInput::install(
        Box::new(source),
        spec.session,
        ports_for(spec),
        ControllerPollOrdinal::new(0),
    )
    .expect("install authoritative controller input");

    ACTIVE_SPEC.with(|s| s.set(Some(spec)));
    GUEST_FRAMES_DONE.with(|c| c.set(0));
    WORKER_MSGS_HANDLED.with(|c| c.set(0));

    unsafe { boot_thread0(rdram.as_mut_ptr(), rdram.len(), synthetic_title_entry, 0, 10) };

    let mut steps = 0usize;
    while GUEST_FRAMES_DONE.with(Cell::get) < spec.polls {
        while run_one_step() {
            steps += 1;
            assert!(steps < 50_000, "{label}: guest exceeded step budget");
        }
        let next = next_device_deadline()
            .unwrap_or_else(|| panic!("{label}: stalled with no device deadline"));
        let advance = advance_virtual_time(next);
        assert!(
            advance.controller_input_wait().is_none(),
            "{label}: unexpected missing controller input"
        );
    }
    // Let thread 0 enter its final `osRecvMesg(OS_MESG_BLOCK)` so all threads
    // (thread 0 + worker threads) are suspended inside `extern "C"` shims.
    while run_one_step() {
        steps += 1;
        assert!(steps < 50_000, "{label}: guest exceeded park step budget");
    }

    assert!(
        audio_samples.load(Ordering::Relaxed) > 0,
        "{label}: expected real audio samples delivered to ThreadedTestAudioBackend"
    );
    assert_eq!(
        WORKER_MSGS_HANDLED.with(Cell::get),
        spec.polls,
        "{label}: worker thread(s) should handle one message per frame"
    );

    let digest = simulation_state_digest()
        .unwrap_or_else(|error| panic!("{label}: simulation_state_digest failed: {error}"));

    drop(input_guard);
    ACTIVE_SPEC.with(|s| s.set(None));

    let expected_threads = 1 + spec.worker_threads;
    let summary = teardown_and_reset_session();
    assert_eq!(
        summary,
        SessionTeardownSummary {
            threads: expected_threads,
            reclaimed_coroutines: expected_threads,
        },
        "{label}: unexpected teardown summary"
    );

    // Synchronous teardown proofs (before returning from teardown_and_reset_session).
    assert!(
        audio_dropped.load(Ordering::SeqCst),
        "{label}: audio backend was not dropped during teardown"
    );
    assert!(
        audio_worker_exited.load(Ordering::SeqCst),
        "{label}: audio worker thread was not joined during teardown"
    );

    // Exact OS thread count proof (zero leaked threads).
    assert_os_thread_count_returns_to(baseline_threads, label);

    // Full TLS & host-state reset proofs.
    assert_eq!(sim_time(), 0, "{label}: sim_time did not reset");
    assert_eq!(retrace_cadence(), None, "{label}: retrace_cadence did not reset");
    assert_eq!(last_render_error(), None, "{label}: last_render_error did not reset");
    assert_eq!(last_audio_error(), None, "{label}: last_audio_error did not reset");
    assert_eq!(ai_status_stats(), (0, 0), "{label}: ai_status_stats did not reset");
    assert_eq!(
        audio_priority_vi_join_skips(),
        0,
        "{label}: vi_join_skips did not reset"
    );
    assert_eq!(
        concurrent_vi_presentations(),
        0,
        "{label}: concurrent_vi_presentations did not reset"
    );
    assert_eq!(
        rdp_deadline_stall_stats(),
        (0, 0),
        "{label}: rdp_deadline_stall_stats did not reset"
    );
    assert!(
        !unsupported_events_armed(),
        "{label}: unsupported_events remained armed"
    );
    let snapshot = host_evidence_snapshot();
    assert!(!snapshot.rom_installed, "{label}: rom_installed remained true");
    assert!(snapshot.installed_rom.is_none(), "{label}: installed_rom leaked");
    assert!(!snapshot.registered_rdram.present, "{label}: registered_rdram leaked");
    assert!(snapshot.thread_handles.is_empty(), "{label}: thread_handles leaked");
    assert!(snapshot.timer_handles.is_empty(), "{label}: timer_handles leaked");
    assert_eq!(snapshot.cart_rom_handle_vram, None, "{label}: cart handle leaked");
    assert_eq!(snapshot.flash_handle_vram, None, "{label}: flash handle leaked");
    assert_eq!(snapshot.leo_disk, None, "{label}: leo_disk leaked");
    assert_eq!(
        snapshot.debug_hardware,
        DebugHardware::None,
        "{label}: debug_hardware leaked"
    );

    digest
}

fn hex_digest(digest: SimulationStateDigest) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn run_child(test_name: &str, mode: &str) -> String {
    let output = Command::new(std::env::current_exe().expect("locate session_teardown binary"))
        .arg("--exact")
        .arg(test_name)
        .arg("--nocapture")
        .arg("--test-threads=1")
        .env(CHILD_ENV, mode)
        .output()
        .expect("launch session_teardown child");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "child mode={mode} failed: status={}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stdout.contains("1 passed"),
        "child mode={mode} ran 0 matching tests (renamed test?)\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

fn extract_line_value<'a>(stdout: &'a str, prefix: &str) -> &'a str {
    stdout
        .lines()
        .find_map(|line| line.split_once(prefix).map(|(_, value)| value.trim()))
        .unwrap_or_else(|| panic!("missing {prefix} in child stdout:\n{stdout}"))
}

#[test]
fn sequential_multi_title_sessions_leak_zero_threads_and_match_digests() {
    match std::env::var(CHILD_ENV).as_deref() {
        Ok(MODE_FRESH_B) => {
            let baseline = os_thread_count();
            let digest_b = run_single_title_session(TITLE_B, baseline, "fresh-B");
            println!("\nFRESH_B_DIGEST={}", hex_digest(digest_b));
            return;
        }
        Ok(MODE_AB_AB) => {
            let baseline = os_thread_count();
            // Pristine snapshot before any session runs, to compare post-teardown against.
            let pristine = host_evidence_snapshot();

            let digest_a1 = run_single_title_session(TITLE_A, baseline, "session-1-TitleA");
            assert_eq!(
                host_evidence_snapshot(),
                pristine,
                "post-TitleA host_evidence_snapshot must match pristine state"
            );

            let digest_b1 = run_single_title_session(TITLE_B, baseline, "session-2-TitleB");
            assert_ne!(
                digest_a1, digest_b1,
                "distinct titles must produce distinct simulation digests"
            );
            assert_eq!(
                host_evidence_snapshot(),
                pristine,
                "post-TitleB host_evidence_snapshot must match pristine state"
            );

            let digest_a2 = run_single_title_session(TITLE_A, baseline, "session-3-TitleA-reboot");
            assert_eq!(
                digest_a2, digest_a1,
                "Title A second-boot digest after intervening Title B must be byte-identical"
            );

            let digest_b2 = run_single_title_session(TITLE_B, baseline, "session-4-TitleB-reboot");
            assert_eq!(
                digest_b2, digest_b1,
                "Title B second-boot digest must be byte-identical"
            );

            // Idempotent teardown on an already-reset thread.
            assert_eq!(
                teardown_and_reset_session(),
                SessionTeardownSummary {
                    threads: 0,
                    reclaimed_coroutines: 0,
                }
            );
            assert_os_thread_count_returns_to(baseline, "post-idempotent-teardown");

            println!("\nB1_DIGEST={}", hex_digest(digest_b1));
            println!("B2_DIGEST={}", hex_digest(digest_b2));
            return;
        }
        _ => {}
    }

    let fresh_out = run_child(
        "sequential_multi_title_sessions_leak_zero_threads_and_match_digests",
        MODE_FRESH_B,
    );
    let fresh_b = extract_line_value(&fresh_out, "FRESH_B_DIGEST=");

    let ab_out = run_child(
        "sequential_multi_title_sessions_leak_zero_threads_and_match_digests",
        MODE_AB_AB,
    );
    let b1 = extract_line_value(&ab_out, "B1_DIGEST=");
    let b2 = extract_line_value(&ab_out, "B2_DIGEST=");

    assert_eq!(
        b1, fresh_b,
        "Title B booted after Title A in the same OS process must match a cold Title B process"
    );
    assert_eq!(
        b2, fresh_b,
        "Title B second in-process boot must match a cold Title B process"
    );
}

#[test]
fn repeated_coroutine_reclamation_and_sequential_emu_threads_leak_zero_threads() {
    if std::env::var(CHILD_ENV).as_deref() == Ok(MODE_STRESS_RECLAIM) {
        let baseline = os_thread_count();

        // 12 sequential boot -> suspend 3 extern "C" coroutines -> teardown cycles
        // on the same OS thread (36 x 8 MiB = 288 MiB of coroutine stacks reclaimed).
        // Warm up 1 cycle first so one-time process allocations settle, then measure
        // virtual address space growth across the remaining 11 cycles (33 x 8 MiB =
        // 264 MiB if stacks were leaked).
        let mut first_digest = None;
        #[cfg(target_os = "macos")]
        let mut vsize_after_warmup = 0u64;
        for cycle in 0..12 {
            let digest = run_single_title_session(
                TITLE_B,
                baseline,
                &format!("same-thread-cycle-{cycle}"),
            );
            if let Some(expected) = first_digest {
                assert_eq!(digest, expected, "cycle {cycle} digest drifted");
            } else {
                first_digest = Some(digest);
                #[cfg(target_os = "macos")]
                {
                    vsize_after_warmup = os_virtual_size_bytes();
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            let vsize_after_stress = os_virtual_size_bytes();
            let growth_bytes = vsize_after_stress.saturating_sub(vsize_after_warmup);
            // 33 leaked 8 MiB coroutine stacks would add >= 264 MiB of virtual space.
            const MAX_ALLOWED_GROWTH_BYTES: u64 = 128 * 1024 * 1024;
            assert!(
                growth_bytes < MAX_ALLOWED_GROWTH_BYTES,
                "virtual address space grew by {} MiB across 11 teardown cycles (expected stack munmap reclamation)",
                growth_bytes / (1024 * 1024),
            );
        }

        // Sequential dedicated `fn64-emu`-style OS threads (A -> B -> A -> B).
        let expected_b = first_digest.unwrap();
        let mut expected_a = None;
        for (idx, spec) in [TITLE_A, TITLE_B, TITLE_A, TITLE_B].into_iter().enumerate() {
            let emu_handle = std::thread::Builder::new()
                .name(format!("fn64-emu-{idx}"))
                .spawn(move || {
                    // `baseline + 1` accounts for this dedicated emulation thread.
                    run_single_title_session(spec, baseline + 1, &format!("emu-thread-{idx}"))
                })
                .expect("spawn fn64-emu thread");
            let digest = emu_handle.join().expect("join fn64-emu thread");
            assert_os_thread_count_returns_to(baseline, &format!("after-emu-thread-{idx}"));
            if spec.session == SESSION_A {
                if let Some(prev_a) = expected_a {
                    assert_eq!(digest, prev_a, "dedicated-thread Title A digest drifted");
                } else {
                    expected_a = Some(digest);
                }
            } else {
                assert_eq!(digest, expected_b, "dedicated-thread Title B digest drifted");
            }
        }
        return;
    }

    run_child(
        "repeated_coroutine_reclamation_and_sequential_emu_threads_leak_zero_threads",
        MODE_STRESS_RECLAIM,
    );
}

struct StubContinuingBackend {
    resumes: Arc<AtomicU64>,
    dropped: Arc<AtomicBool>,
}

impl Drop for StubContinuingBackend {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl RenderBackend for StubContinuingBackend {
    fn create(&mut self, _cfg: &RenderConfig) -> Result<(), fn64_render::RenderError> {
        Ok(())
    }

    fn observe_non_rdp_write16(
        &mut self,
        _write: fn64_render::NonRdpWrite16,
    ) -> fn64_render::NonRdpWrite16Disposition {
        fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
    }

    fn process_task(
        &mut self,
        _rdram: &mut [u8],
        _rsp_memory: &mut fn64_runtime::RspMemory,
        _task: &fn64_render::OsTask,
        _output_addr: u32,
    ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
        panic!("continuing backend enters via process_task_chunk")
    }

    fn process_task_chunk(
        &mut self,
        _rdram: &mut [u8],
        _rsp_memory: &mut fn64_runtime::RspMemory,
        _task: &fn64_render::OsTask,
        _output_addr: u32,
        step: fn64_render::RenderTaskStep,
    ) -> Result<fn64_render::RenderTaskChunkStatus, fn64_render::RenderError> {
        match step {
            fn64_render::RenderTaskStep::Start => Ok(fn64_render::RenderTaskChunkStatus::Continue(
                fn64_render::RenderTaskContinuation::new(1),
            )),
            fn64_render::RenderTaskStep::Resume(_) => {
                self.resumes.fetch_add(1, Ordering::SeqCst);
                panic!("teardown must discard, never resume, retained HLE continuation")
            }
        }
    }

    fn task_chunking(&self) -> fn64_render::RenderTaskChunking {
        fn64_render::RenderTaskChunking::Resumable
    }

    fn last_dp_full_sync(&self) -> fn64_render::DpFullSyncStatus {
        fn64_render::DpFullSyncStatus::NotReached
    }

    fn present(
        &mut self,
        _request: fn64_render::PresentRequest<'_>,
    ) -> Result<(), fn64_render::RenderError> {
        Ok(())
    }

    fn resize(&mut self, _width: u32, _height: u32) {}

    fn supported_ucodes(&self) -> &[fn64_render::UcodeId] {
        &[]
    }
}

impl fn64_render::RawDpcBackend for StubContinuingBackend {}
impl fn64_render::SettingsSink for StubContinuingBackend {}

#[test]
fn teardown_discards_inflight_hle_continuation_and_allows_next_session() {
    if std::env::var(CHILD_ENV).as_deref() == Ok(MODE_INFLIGHT_RENDER) {
        const HEADER_OFF: usize = 0x40;
        const BOOT_OFF: usize = 0x400;
        const UCODE_OFF: usize = BOOT_OFF + 32;

        let baseline = os_thread_count();
        load_rom(Vec::new());
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        rdram[HEADER_OFF..HEADER_OFF + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
        let mtc0 = |rt: u32, rd: u32| (0x10 << 26) | (0x04 << 21) | (rt << 16) | (rd << 11);
        let boot = [
            0x2402_0000 | UCODE_OFF as u32,
            mtc0(2, 1),
            0x2403_1080,
            mtc0(3, 0),
            0x2404_0007,
            mtc0(4, 2),
            0x0800_0020,
            0x2407_7777,
        ];
        for (index, word) in boot.into_iter().enumerate() {
            let offset = BOOT_OFF + index * 4;
            rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
        }
        for (field, value) in [
            (0x08, BOOT_OFF as u32),
            (0x0c, 32),
            (0x10, UCODE_OFF as u32),
            (0x14, 8),
        ] {
            rdram[HEADER_OFF + field..HEADER_OFF + field + 4]
                .copy_from_slice(&value.to_ne_bytes());
        }

        unsafe { fn64_abi::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        let resumes = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        set_render_backend(
            Box::new(StubContinuingBackend {
                resumes: Arc::clone(&resumes),
                dropped: Arc::clone(&dropped),
            }),
            rdram.len(),
        );

        let mut ctx = ctx_zeroed();
        ctx.r4 = kseg0(HEADER_OFF as u32);
        unsafe { fn64_abi::osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut ctx) };
        unsafe { fn64_abi::osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

        let summary = teardown_and_reset_session();
        assert_eq!(
            summary,
            SessionTeardownSummary {
                threads: 0,
                reclaimed_coroutines: 0,
            }
        );
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(resumes.load(Ordering::SeqCst), 0);
        assert_os_thread_count_returns_to(baseline, "post-inflight-hle-teardown");

        // Next session boots and runs cleanly on the same thread.
        let _ = run_single_title_session(TITLE_A, baseline, "post-hle-TitleA");
        return;
    }

    run_child(
        "teardown_discards_inflight_hle_continuation_and_allows_next_session",
        MODE_INFLIGHT_RENDER,
    );
}

#[test]
fn stale_input_guards_from_prior_session_do_not_clobber_next_session() {
    let _ = teardown_and_reset_session();

    // Case 1: AuthoritativeControllerInput kept alive across teardown.
    let (_ingress_a, source_a) = bounded_input_loopback(
        SESSION_A,
        ports_for(TITLE_A),
        NonZeroUsize::new(4).unwrap(),
        ControllerPollOrdinal::new(0),
    )
    .unwrap();
    let stale_auth_guard = AuthoritativeControllerInput::install(
        Box::new(source_a),
        SESSION_A,
        ports_for(TITLE_A),
        ControllerPollOrdinal::new(0),
    )
    .expect("install session A authoritative input");

    let _ = teardown_and_reset_session();

    // Session B can immediately install its own authoritative input guard.
    let (_ingress_b, source_b) = bounded_input_loopback(
        SESSION_B,
        ports_for(TITLE_B),
        NonZeroUsize::new(4).unwrap(),
        ControllerPollOrdinal::new(0),
    )
    .unwrap();
    let live_b_guard = AuthoritativeControllerInput::install(
        Box::new(source_b),
        SESSION_B,
        ports_for(TITLE_B),
        ControllerPollOrdinal::new(0),
    )
    .expect("install session B authoritative input after teardown");

    // Dropping Session A's stale guard must neither panic nor remove Session B's
    // authoritative source or controller ports.
    drop(stale_auth_guard);
    assert_eq!(
        fn64_abi::authoritative_controller_poll_ordinal(),
        Some(ControllerPollOrdinal::new(0)),
        "stale Session A guard must not clear Session B authoritative source"
    );
    drop(live_b_guard);

    // Case 2: ControllerReadOverride kept alive across teardown.
    let stale_override = ControllerReadOverride::install([true, true, false, false], |_| ContInput {
        button: 0x1234,
        stick_x: 1,
        stick_y: 2,
    });
    let _ = teardown_and_reset_session();
    let live_override = ControllerReadOverride::install([true, false, false, false], |_| ContInput {
        button: 0x5678,
        stick_x: 3,
        stick_y: 4,
    });
    drop(stale_override);
    // Installing a second override while Session B's is live must still panic,
    // proving Session B's override was NOT cleared by dropping Session A's guard.
    let dup = std::panic::catch_unwind(|| {
        let _second = ControllerReadOverride::install([true, false, false, false], |_| ContInput {
            button: 0,
            stick_x: 0,
            stick_y: 0,
        });
    });
    assert!(
        dup.is_err(),
        "stale Session A override drop must not clear Session B's active override"
    );
    drop(live_override);
    let _ = teardown_and_reset_session();
}

#[test]
fn teardown_traps_loudly_when_called_from_inside_guest_or_after_process_exit() {
    if std::env::var(CHILD_ENV).as_deref() == Ok(MODE_AFTER_PROCESS_EXIT) {
        // 1. Inside an active guest coroutine context (pure Rust frame so the
        //    panic unwinds cleanly instead of aborting across extern "C") ->
        //    loud panic with the expected message.
        let guest_trap = std::thread::spawn(|| {
            let mut coro = corosensei::Coroutine::<
                fn64_runtime::Resume,
                fn64_runtime::Yield,
                (),
            >::new(|yielder, _| {
                fn64_abi::with_active_yielder(1, std::ptr::null_mut(), yielder, || {
                    let _ = teardown_and_reset_session();
                });
            });
            let _ = coro.resume(fn64_runtime::Resume::Start);
        })
        .join();
        let guest_err = guest_trap.expect_err(
            "calling teardown_and_reset_session from inside an active guest coroutine must trap",
        );
        let guest_msg = guest_err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| guest_err.downcast_ref::<&str>().copied())
            .expect("guest teardown trap must carry a string panic message");
        assert!(
            guest_msg.contains("cannot run from inside an active guest coroutine"),
            "unexpected guest teardown panic message: {guest_msg:?}"
        );

        // 2. After prepare_process_exit -> loud panic.
        let _ = prepare_process_exit();
        let after_exit_err = std::panic::catch_unwind(teardown_and_reset_session).expect_err(
            "teardown_and_reset_session must trap after prepare_process_exit sealed the runtime",
        );
        let after_exit_msg = after_exit_err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| after_exit_err.downcast_ref::<&str>().copied())
            .expect("post-exit teardown trap must carry a string panic message");
        assert!(
            after_exit_msg.contains("after prepare_process_exit sealed the runtime"),
            "unexpected post-exit teardown panic message: {after_exit_msg:?}"
        );
        return;
    }

    run_child(
        "teardown_traps_loudly_when_called_from_inside_guest_or_after_process_exit",
        MODE_AFTER_PROCESS_EXIT,
    );
}

struct PanickingDropBackend;

impl Drop for PanickingDropBackend {
    fn drop(&mut self) {
        panic!("simulated backend panic during teardown");
    }
}

impl RenderBackend for PanickingDropBackend {
    fn create(&mut self, _cfg: &RenderConfig) -> Result<(), fn64_render::RenderError> {
        Ok(())
    }

    fn observe_non_rdp_write16(
        &mut self,
        _write: fn64_render::NonRdpWrite16,
    ) -> fn64_render::NonRdpWrite16Disposition {
        fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
    }

    fn process_task(
        &mut self,
        _rdram: &mut [u8],
        _rsp_memory: &mut fn64_runtime::RspMemory,
        _task: &fn64_render::OsTask,
        _output_addr: u32,
    ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
        unreachable!("PanickingDropBackend does not execute tasks")
    }

    fn present(
        &mut self,
        _request: fn64_render::PresentRequest<'_>,
    ) -> Result<(), fn64_render::RenderError> {
        Ok(())
    }

    fn resize(&mut self, _width: u32, _height: u32) {}

    fn supported_ucodes(&self) -> &[fn64_render::UcodeId] {
        &[]
    }
}

impl fn64_render::RawDpcBackend for PanickingDropBackend {}
impl fn64_render::SettingsSink for PanickingDropBackend {}

#[test]
fn backend_drop_panic_mid_teardown_still_reclaims_coroutines_and_resets_session() {
    if std::env::var(CHILD_ENV).as_deref() == Ok(MODE_PANIC_MID_TEARDOWN) {
        let baseline = os_thread_count();
        let pristine = host_evidence_snapshot();
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        load_rom(vec![0x55; 0x1000]);
        configure_tv_type(TvType::Ntsc);
        set_render_backend(Box::new(PanickingDropBackend), rdram.len());

        // Boot a real extern "C" guest coroutine that suspends on osRecvMesg.
        extern "C" fn park_in_c(rdram: *mut u8, ctx: *mut RecompContext) {
            unsafe {
                let mut c = ctx_zeroed();
                c.r4 = kseg0(PARK_QUEUE_ADDR);
                c.r5 = kseg0(PARK_BUF_ADDR);
                c.r6 = 2;
                osCreateMesgQueue_recomp(rdram, &mut c);
                let mut r = ctx_zeroed();
                r.r4 = kseg0(PARK_QUEUE_ADDR);
                r.r5 = 0;
                r.r6 = OS_MESG_BLOCK;
                osRecvMesg_recomp(rdram, &mut r);
                let _ = ctx;
            }
        }
        unsafe { boot_thread0(rdram.as_mut_ptr(), rdram.len(), park_in_c, 1, 10) };
        assert!(run_one_step());

        let err = std::panic::catch_unwind(teardown_and_reset_session)
            .expect_err("panicking backend drop must still propagate");
        let msg = err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| err.downcast_ref::<&str>().copied())
            .expect("backend drop panic message");
        assert!(
            msg.contains("simulated backend panic during teardown"),
            "unexpected panic payload: {msg:?}"
        );

        // Even though backend drop panicked, coroutines were already reclaimed
        // (zero abort on exit) and HostState + TLS were cleanly reset.
        assert_eq!(host_evidence_snapshot(), pristine);
        assert_eq!(
            teardown_and_reset_session(),
            SessionTeardownSummary {
                threads: 0,
                reclaimed_coroutines: 0,
            }
        );
        // Subsequent session runs cleanly on the same OS thread.
        let _ = run_single_title_session(TITLE_A, baseline, "post-backend-panic-TitleA");
        return;
    }

    run_child(
        "backend_drop_panic_mid_teardown_still_reclaims_coroutines_and_resets_session",
        MODE_PANIC_MID_TEARDOWN,
    );
}
