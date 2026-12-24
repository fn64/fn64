//! #1087 step 3: a chunked HLE task takes the same guest time however often
//! the host asks for time.
use super::*;
use fn64_render::{RenderTaskChunkStatus, RenderTaskContinuation, RenderTaskStep};

const CHUNKS: u64 = 5;

/// Commits one chunk per call and finishes with chunk `CHUNKS`.
struct Chunks;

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
        Ok(if done == CHUNKS {
            RenderTaskChunkStatus::Complete
        } else {
            RenderTaskChunkStatus::Continue(RenderTaskContinuation::new(done))
        })
    }

    fn task_chunking(&self) -> fn64_render::RenderTaskChunking {
        fn64_render::RenderTaskChunking::Resumable
    }

    fn last_dp_full_sync(&self) -> fn64_render::DpFullSyncStatus {
        fn64_render::DpFullSyncStatus::NotReached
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

/// Start the task at cycle 0, then let the host ask for `stride` cycles at a
/// time, `asks` times per stop. Returns the cycle MI-SP rises.
fn completes_at(stride: u64, asks: u32) -> u64 {
    const HEADER: usize = 0x40;
    crate::load_rom(Vec::new());
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    let mut rdram = vec![0u8; 0x400];
    rdram[HEADER..HEADER + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    admit_synthetic_hle_task(&mut rdram, HEADER, &mut ctx);
    prepare_renderer_rdram(&mut rdram);
    set_render_backend(Box::new(Chunks), rdram.len());
    // SAFETY: `rdram` outlives the task, which `drop_backends` ends.
    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    let at = loop {
        for _ in 0..asks {
            crate::advance_virtual_time(crate::sim_time());
        }
        crate::advance_virtual_time(crate::sim_time() + stride);
        assert!(crate::sim_time() < 1_000_000, "the task never completed");
        let raised = with_host(|host| {
            let sp =
                fn64_runtime::DeviceTraceKind::MiInterruptRaised(fn64_runtime::InterruptSource::Sp);
            let mut trace = host.device_fabric.trace().iter();
            trace
                .find(|event| event.kind == sp)
                .map(|event| event.at.get())
        });
        if let Some(at) = raised {
            break at;
        }
    };
    drop_backends();
    at
}

#[test]
#[ignore = "#1087 step 3: a chunk runs at each host request for time"]
fn s3_a_host_cut_does_not_move_a_chunked_hle_completion() {
    fn64_cpu_runtime::cpi::set_issue_timing(Some(fn64_cpu_runtime::cpi::TransferPolicy::Carry));
    let one_large = completes_at(10_000, 0);
    let seen = [(1, 0), (7, 0), (1_000, 0), (10_000, 1), (10_000, 9)]
        .map(|(stride, asks)| ((stride, asks), completes_at(stride, asks)));
    let want = seen.map(|(host, _)| (host, one_large));
    assert_eq!(seen, want);
}
