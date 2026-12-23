//! Count all process-wide creations, but only charge synchronous time on
//! the calling thread. The presentation thread never stalls a pump directly.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static CREATED: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static CREATION_NS: Cell<u64> = const { Cell::new(0) };
}

pub fn pipeline_totals() -> (u64, u64) {
    (CREATED.load(Ordering::Relaxed), CREATION_NS.get())
}

fn timed<T>(create: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let pipeline = create();
    CREATION_NS.set(CREATION_NS.get() + start.elapsed().as_nanos() as u64);
    CREATED.fetch_add(1, Ordering::Relaxed);
    pipeline
}

pub(crate) trait PipelineDevice {
    fn recorded_compute_pipeline(
        &self,
        desc: &wgpu::ComputePipelineDescriptor<'_>,
    ) -> wgpu::ComputePipeline;
    fn recorded_render_pipeline(
        &self,
        desc: &wgpu::RenderPipelineDescriptor<'_>,
    ) -> wgpu::RenderPipeline;
}

impl PipelineDevice for wgpu::Device {
    fn recorded_compute_pipeline(
        &self,
        desc: &wgpu::ComputePipelineDescriptor<'_>,
    ) -> wgpu::ComputePipeline {
        timed(|| self.create_compute_pipeline(desc))
    }

    fn recorded_render_pipeline(
        &self,
        desc: &wgpu::RenderPipelineDescriptor<'_>,
    ) -> wgpu::RenderPipeline {
        timed(|| self.create_render_pipeline(desc))
    }
}

#[test]
fn perf_pipeline_work_on_another_thread_only_changes_the_count() {
    let (count, local) = pipeline_totals();
    let worker_ns = std::thread::spawn(|| {
        timed(|| std::thread::sleep(std::time::Duration::from_millis(30)));
        pipeline_totals().1
    })
    .join()
    .unwrap();
    let (after, current) = pipeline_totals();
    assert!(worker_ns >= 30_000_000);
    assert!(after > count);
    assert_eq!(current, local);
}
