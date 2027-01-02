//! #1087 step 3: an RSP or HLE wait takes the same guest time however often the
//! host asks for time.
use super::*;
use fn64_render::{RenderTaskChunkStatus, RenderTaskContinuation, RenderTaskStep};

const CHUNKS: u64 = 5;

/// Commits one chunk per call and completes or yields with the last one.
struct Chunks {
    count: u64,
    yields: bool,
    full_sync: fn64_render::DpFullSyncStatus,
}

impl RenderBackend for Chunks {
    fn create(&mut self, _cfg: &RenderConfig) -> Result<(), RenderError> {
        Ok(())
    }

    no_rust_hidden_sidecar!();

    fn process_task(
        &mut self,
        _rdram: &mut [u8],
        _rsp_memory: &mut fn64_runtime::RspMemory,
        _task: &fn64_render::OsTask,
        _output_addr: u32,
    ) -> Result<FrameStatus, RenderError> {
        panic!("a resumable backend runs in chunks")
    }

    fn process_task_chunk(
        &mut self,
        _rdram: &mut [u8],
        _rsp_memory: &mut fn64_runtime::RspMemory,
        _task: &fn64_render::OsTask,
        _output_addr: u32,
        step: RenderTaskStep,
    ) -> Result<RenderTaskChunkStatus, RenderError> {
        let done = match step {
            RenderTaskStep::Start => 1,
            RenderTaskStep::Resume(token) => token.get() + 1,
        };
        Ok(if done == self.count {
            if self.yields {
                RenderTaskChunkStatus::Yielded
            } else {
                RenderTaskChunkStatus::Complete
            }
        } else {
            RenderTaskChunkStatus::Continue(RenderTaskContinuation::new(done))
        })
    }

    fn task_chunking(&self) -> fn64_render::RenderTaskChunking {
        fn64_render::RenderTaskChunking::Resumable
    }

    fn last_dp_full_sync(&self) -> fn64_render::DpFullSyncStatus {
        self.full_sync
    }

    fn present(&mut self, _request: fn64_render::PresentRequest<'_>) -> Result<(), RenderError> {
        Ok(())
    }

    fn resize(&mut self, _w: u32, _h: u32) {}

    fn supported_ucodes(&self) -> &[UcodeId] {
        &[]
    }
}

impl RawDpcBackend for Chunks {}
impl SettingsSink for Chunks {}

const HEADER: usize = 0x40;
const SP_STATUS: u64 = 0xffff_ffff_a404_0010;

fn select_issue_clock() {
    fn64_cpu_runtime::cpi::set_issue_timing(Some(fn64_cpu_runtime::cpi::TransferPolicy::Carry));
}

/// Start the chunked task at cycle 0.
fn start_chunks() -> Vec<u8> {
    start_chunks_of(CHUNKS, false, fn64_render::DpFullSyncStatus::NotReached)
}

fn start_chunks_of(count: u64, yields: bool, full_sync: fn64_render::DpFullSyncStatus) -> Vec<u8> {
    crate::load_rom(Vec::new());
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    let mut rdram = vec![0u8; 0x400];
    rdram[HEADER..HEADER + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    admit_synthetic_hle_task(&mut rdram, HEADER, &mut ctx);
    prepare_renderer_rdram(&mut rdram);
    set_render_backend(Box::new(Chunks { count, yields, full_sync }), rdram.len());
    // SAFETY: `rdram` outlives the task, which `drop_backends` ends.
    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    rdram
}

/// The first cycle at which the RSP completed a task.
fn completed_at() -> Option<u64> {
    with_host(|host| {
        let mut trace = host.device_fabric.trace().iter();
        trace
            .find(|event| {
                matches!(
                    event.kind,
                    fn64_runtime::DeviceTraceKind::RcpTaskComplete(_)
                )
            })
            .map(|event| event.at.get())
    })
}

/// Let the host ask for `stride` cycles at a time, first `asks` times for the
/// time it already has, until the RSP completes its task.
fn run_host(stride: u64, asks: u32) -> u64 {
    loop {
        for _ in 0..asks {
            crate::advance_virtual_time(crate::sim_time());
        }
        crate::advance_virtual_time(crate::sim_time() + stride);
        assert!(crate::sim_time() < 1_000_000, "the task never completed");
        if let Some(at) = completed_at() {
            return at;
        }
    }
}

const HOSTS: [(u64, u32); 5] = [(1, 0), (7, 0), (1_000, 0), (200_000, 1), (200_000, 9)];

/// Every host must see `run` end in the same cycle as one large advance.
fn same_for_every_host(run: impl Fn(u64, u32) -> u64) -> u64 {
    select_issue_clock();
    let one_large = run(200_000, 0);
    let seen = HOSTS.map(|(stride, asks)| ((stride, asks), run(stride, asks)));
    assert_eq!(seen, HOSTS.map(|host| (host, one_large)));
    one_large
}

#[test]
fn s3_a_host_cut_does_not_move_a_chunked_hle_completion() {
    // Few chunks end with the microcode floor, like a task without chunks.
    // Many run past it, and it adds nothing to them.
    for (chunks, yields, past_the_floor) in [
        (1, false, false),
        (2, false, false),
        (CHUNKS, false, false),
        (CHUNKS, true, false),
        (2_000, false, true),
    ] {
        same_for_every_host(|stride, asks| {
            let _rdram = start_chunks_of(chunks, yields, fn64_render::DpFullSyncStatus::NotReached);
            let chunks_end = next_hle_chunk_at().map(|first| {
                assert_eq!(crate::next_device_deadline(), Some(first));
                // One RCP cycle is two master cycles, rounded up. The first
                // chunk also pays its rspboot.
                first + 2 * (chunks - 1)
            });
            let at = run_host(stride, asks);
            drop_backends();
            let want = if past_the_floor {
                chunks_end.expect("the first chunk is running")
            } else {
                SYNTHETIC_HLE_GFX_SP_LATENCY
            };
            assert_eq!(at, want, "{chunks} chunks, yields: {yields}");
            assert!(at >= SYNTHETIC_HLE_GFX_SP_LATENCY);
            at
        });
    }
}

/// The block clock runs one chunk per host request, so a host that asks too
/// seldom still completes the task late. Play keeps that until it switches
/// clocks. The microcode floor hides it from the other hosts here.
#[test]
fn control_the_block_clock_steps_a_chunk_per_host_request() {
    let seen = HOSTS.map(|(stride, asks)| {
        let _rdram = start_chunks();
        let at = run_host(stride, asks);
        drop_backends();
        at
    });
    assert_eq!(seen, [3_017, 3_017, 3_017, 200_002, 3_017]);
}

/// The CPU asks for a yield inside the first chunk. The task yields where that
/// chunk ends, wherever the request fell and however the host cut the time.
#[test]
fn s3_a_yield_request_takes_effect_where_the_chunk_ends() {
    for request_at in [0, 1, 2] {
        same_for_every_host(|stride, asks| {
            let _rdram = start_chunks();
            let ends = next_hle_chunk_at().expect("the first chunk is running");
            assert!(request_at < ends);
            crate::advance_virtual_time(request_at);
            crate::pi::write_live_sp_status(fn64_runtime::SP_SET_YIELD);
            let at = run_host(stride, asks);
            assert_ne!(
                crate::pi::live_sp_status() & fn64_runtime::SP_STATUS_YIELDED,
                0
            );
            assert_eq!(at, ends + 2, "one RCP cycle after the chunk");
            drop_backends();
            at
        });
    }
}

/// `osSpTaskLoad` waits for a chunked task to halt. The load returns in the
/// cycle the last chunk completes.
#[test]
fn s3_a_load_waits_for_a_chunked_task_without_adding_time() {
    const NEXT: usize = 0x3000;
    let halts = same_for_every_host(|stride, asks| {
        let _rdram = start_chunks();
        let at = run_host(stride, asks);
        drop_backends();
        at
    });
    let mut rdram = start_chunks();
    write_test_task_header(
        &mut rdram,
        NEXT,
        OsTaskHeader {
            task_type: fn64_runtime::M_GFXTASK,
            ucode_boot: 0x8000_3100,
            ucode_boot_size: 8,
            ..OsTaskHeader::default()
        },
    );
    assert_eq!(load_on_a_guest_thread(&mut rdram, NEXT, false), Some(halts));
    drop_backends();
}

/// Load the task at `header` from a guest thread and perhaps start it. Returns
/// when the load came back.
fn load_on_a_guest_thread(rdram: &mut [u8], header: usize, start: bool) -> Option<u64> {
    let ram = rdram.as_mut_ptr() as usize;
    let loaded = Rc::new(Cell::new(None));
    let seen = Rc::clone(&loaded);
    spawn_test_thread(1, 10, move || {
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0000 + header as u64;
        // SAFETY: `rdram` outlives the thread, which ends in this test.
        unsafe {
            osSpTaskLoad_recomp(ram as *mut u8, &mut ctx);
            seen.set(Some(crate::sim_time()));
            if start {
                osSpTaskStartGo_recomp(ram as *mut u8, &mut ctx);
            }
        }
    });
    for _ in 0..64 {
        if loaded.get().is_some() || !run_one_step() {
            break;
        }
    }
    loaded.get()
}

/// The CPU halts a task that the renderer has drawn up to its FullSync, then
/// loads and starts another. The first DP interrupt still comes, the load waits
/// for it, and the second task gets its own.
#[test]
fn a_graphics_load_waits_for_the_full_sync_of_a_halted_task() {
    use fn64_cpu_runtime::cpi::{set_issue_timing, TransferPolicy};
    for clock in [None, Some(TransferPolicy::Carry)] {
        for chunks in [1, 2] {
            set_issue_timing(clock);
            let mut rdram = start_chunks_of(chunks, false, fn64_render::DpFullSyncStatus::Reached);
            crate::advance_virtual_time(100);
            assert!(crate::pi::write_live_device_mmio(
                SP_STATUS,
                fn64_runtime::device::SP_SET_HALT
            ));
            let dp_pending = || {
                with_host(|host| {
                    host.device_fabric
                        .interrupt_pending(fn64_runtime::InterruptSource::Dp)
                })
            };
            assert!(!dp_pending());
            let first_dp = SYNTHETIC_HLE_GFX_SP_LATENCY + 1;
            let loaded = load_on_a_guest_thread(&mut rdram, HEADER, true);
            assert_eq!(loaded, Some(first_dp), "{chunks} chunks");
            assert!(dp_pending());
            with_host(|host| {
                host.device_fabric
                    .clear_interrupt(fn64_runtime::InterruptSource::Dp)
            });
            let sp = first_dp + SYNTHETIC_HLE_GFX_SP_LATENCY;
            for (now, busy) in [(first_dp + 1, true), (sp - 1, true), (sp, false)] {
                crate::advance_virtual_time(now);
                let seen = with_host(|host| host.device_fabric.snapshot().sp_busy);
                assert_eq!(seen, busy, "{chunks} chunks at {now}");
                assert!(!dp_pending());
            }
            crate::advance_virtual_time(sp + 1);
            assert!(dp_pending(), "{chunks} chunks");
            drop_backends();
        }
    }
}

/// A task that ran to its end completes its DP one cycle after its SP. A load
/// in between does not wait, so the next task runs when that DP interrupt comes.
#[test]
fn a_graphics_load_between_sp_and_dp_completion_does_not_wait() {
    select_issue_clock();
    let mut rdram = start_chunks_of(2, false, fn64_render::DpFullSyncStatus::Reached);
    crate::advance_virtual_time(SYNTHETIC_HLE_GFX_SP_LATENCY);
    let busy = || {
        let snapshot = with_host(|host| host.device_fabric.snapshot());
        (snapshot.sp_busy, snapshot.dp_busy)
    };
    assert_eq!(busy(), (false, true));
    let loaded = load_on_a_guest_thread(&mut rdram, HEADER, true);
    assert_eq!(loaded, Some(SYNTHETIC_HLE_GFX_SP_LATENCY));
    crate::advance_virtual_time(SYNTHETIC_HLE_GFX_SP_LATENCY + 1);
    assert_eq!(busy(), (true, false));
    drop_backends();
}

fn kick(rdram: &mut [u8], program: &[u32]) {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    super::dispatch_b::kick_poll_program(rdram, program);
    assert!(lle_poll_pending());
}

/// Wait for SIG0, then BREAK.
const WAIT_FOR_SIG0: [u32; 5] = [0x4002_2000, 0x3042_0080, 0x1040_fffd, 0, 0x0000_000d];

/// The CPU sets SIG0 and clears it with the next store. No time passes between
/// them and the host never runs. The RSP sees the edge in its own cycle.
#[test]
fn s3_a_signal_the_cpu_clears_again_still_wakes_the_rsp() {
    same_for_every_host(|stride, asks| {
        let mut rdram = vec![0u8; 0x1000];
        kick(&mut rdram, &WAIT_FOR_SIG0);
        crate::advance_virtual_time(5_000);
        assert!(crate::pi::write_live_device_mmio(
            SP_STATUS,
            fn64_runtime::SP_SET_YIELD
        ));
        assert!(crate::pi::write_live_device_mmio(
            SP_STATUS,
            fn64_runtime::SP_CLR_YIELD
        ));
        assert!(
            !lle_poll_pending(),
            "the signal wakes the RSP inside the store"
        );
        let at = run_host(stride, asks);
        assert!((5_000..5_100).contains(&at), "halted at {at}");
        at
    });
}

/// The RSP rereads one RDRAM word until the CPU changes it. No signal says so,
/// so the RSP looks again at its retry deadline and only there.
#[test]
fn s3_an_rdram_poll_retries_at_its_own_deadline() {
    same_for_every_host(|stride, asks| {
        let mut rdram = vec![0u8; 0x1000];
        kick(
            &mut rdram,
            &[
                0x2403_0100,
                0x4080_0000,
                0x4083_0800,
                0x4080_1000,
                0x8c02_0000,
                0x1040_fffb,
                0,
                0x0000_000d,
            ],
        );
        let retry = rsp_wait_deadline().expect("the poll has a deadline");
        crate::advance_virtual_time(3_000);
        assert_eq!(rsp_wait_deadline(), Some(retry));
        rdram[0x100..0x104].copy_from_slice(&1u32.to_ne_bytes());
        let at = run_host(stride, asks);
        assert!(
            (retry..retry + 100).contains(&at),
            "retry {retry}, halted at {at}"
        );
        at
    });
}

/// `osSpTaskYield` signals through the library call, not through a store.
#[test]
fn s3_a_yield_call_wakes_the_rsp_in_its_own_cycle() {
    select_issue_clock();
    let mut rdram = vec![0u8; 0x1000];
    kick(&mut rdram, &WAIT_FOR_SIG0);
    crate::advance_virtual_time(5_000);
    // SAFETY: the call reads neither argument.
    unsafe { osSpTaskYield_recomp(std::ptr::null_mut(), std::ptr::null_mut()) };
    let at = run_host(1_000, 0);
    assert!((5_000..5_100).contains(&at), "halted at {at}");
}

const READ_DMA_WAIT_FOR_SIG0: [u32; 9] = [
    0x2403_0100,
    0x4080_0000,
    0x4083_0800,
    0x4080_1000,
    0x4002_2000,
    0x3042_0080,
    0x1040_fffa, // branch back to the DMA setup
    0,
    0x0000_000d,
];

/// A loop that starts an RDRAM read and also tests SIG0 counts as an RDRAM
/// poll. The signal still ends its wait.
#[test]
fn s3_a_signal_wakes_a_loop_that_also_reads_rdram() {
    select_issue_clock();
    let mut rdram = vec![0u8; 0x1000];
    kick(&mut rdram, &READ_DMA_WAIT_FOR_SIG0);
    assert!(rsp_wait_deadline().unwrap() > 50_000);
    crate::advance_virtual_time(5_000);
    assert!(crate::pi::write_live_device_mmio(
        SP_STATUS,
        fn64_runtime::SP_SET_YIELD
    ));
    let at = run_host(1_000, 0);
    assert!((5_000..5_100).contains(&at), "halted at {at}");
}

/// A separate conditional BREAK in the same IMEM must not turn this poll
/// into a paced slice that misses SIG0 between two consecutive CPU stores.
#[test]
fn s3_a_dma_poll_sees_a_signal_pulse_with_another_exit_in_imem() {
    use fn64_audio::rsp::interpreter::RspPoll;

    select_issue_clock();
    let mut rdram = vec![0u8; 0x1000];
    let mut program = READ_DMA_WAIT_FOR_SIG0.to_vec();
    program.extend([
        0x4002_2000,
        0x3042_0100,
        0x1440_0002, // branch to BREAK if SIG1 is set
        0,
        0x2463_0001,
        0x0000_000d,
    ]);
    kick(&mut rdram, &program);
    assert_eq!(
        with_suspended_rsp(|_, wait, _, _| wait),
        Some(SuspendedRspWait::Poll(RspPoll::ReadDma))
    );
    crate::advance_virtual_time(5_000);
    for command in [fn64_runtime::SP_SET_YIELD, fn64_runtime::SP_CLR_YIELD] {
        assert!(crate::pi::write_live_device_mmio(SP_STATUS, command));
    }
    assert!(
        !lle_poll_pending(),
        "SIG0 must wake the RSP inside the store"
    );
    let at = run_host(1_000, 0);
    assert!((5_000..5_100).contains(&at), "halted at {at}");
}

/// The fabric may be ahead of the executor inside a guest slice. A wait that
/// starts there counts from the fabric's time, like the completion would.
#[test]
fn s3_a_wait_counts_from_the_fabric_time() {
    select_issue_clock();
    let retry_after = |store_at: u64| {
        let mut rdram = vec![0u8; 0x1000];
        // Wait for SIG0, then for SIG1.
        kick(
            &mut rdram,
            &[
                0x4002_2000,
                0x3042_0080,
                0x1040_fffd,
                0,
                0x4002_2000,
                0x3042_0100,
                0x1040_fffd,
                0,
                0x0000_000d,
            ],
        );
        let ahead = fn64_runtime::EmulatedInstant::new(store_at);
        assert!(with_host(|host| host
            .device_fabric
            .advance_clock_if_idle(ahead)));
        assert!(crate::pi::write_live_device_mmio(
            SP_STATUS,
            fn64_runtime::SP_SET_YIELD
        ));
        let retry = rsp_wait_deadline().expect("the second wait");
        abandon_lle_poll();
        retry
    };
    assert_eq!(retry_after(700), retry_after(0) + 700);
}

/// The RSP waits for a DMA the CPU starts, first for its busy bit and then for
/// its end. The start is a CPU write, the end a device event. The RSP sees each
/// in its own cycle.
#[test]
fn s3_an_rsp_sees_a_cpu_dma_start_and_end() {
    same_for_every_host(|stride, asks| {
        let mut rdram = vec![0u8; 0x1000];
        kick(
            &mut rdram,
            &[
                0x4002_2000,
                0x3042_0004,
                0x1040_fffd,
                0,
                0x4002_2000,
                0x3042_0004,
                0x1440_fffd,
                0,
                0x0000_000d,
            ],
        );
        crate::advance_virtual_time(5_000);
        for (register, value) in [(0x00, 0x800), (0x04, 0x100), (0x08, 0x1ff)] {
            assert!(crate::pi::write_live_device_mmio(
                SP_STATUS - 0x10 + register,
                value
            ));
        }
        let at = run_host(stride, asks);
        let ended = with_host(|host| {
            let mut trace = host.device_fabric.trace().iter();
            let cleared = fn64_runtime::DeviceTraceKind::SpDmaBusyCleared;
            trace
                .find(|event| event.kind == cleared)
                .map(|event| event.at.get())
        });
        let ended = ended.expect("the DMA ended");
        assert!(ended > 5_000, "the DMA takes time");
        assert!(
            (ended..ended + 100).contains(&at),
            "DMA ended at {ended}, RSP halted at {at}"
        );
        at
    });
}
