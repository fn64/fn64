use super::TriangleTargetExtent;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TrianglePipelineError {
    #[error("wgpu adapter request failed: {0}")]
    RequestAdapter(String),
    #[error("wgpu device request failed: {0}")]
    RequestDevice(String),
    #[error("triangle-pipeline prewarm failed: {0}")]
    PipelinePrewarm(String),
    #[error("triangle-pipeline device recorded {count} uncaptured errors; first={first:?}")]
    DevicePoisoned { count: usize, first: Option<String> },
    #[error("triangle-pipeline target extent is empty: {width}x{height}")]
    ZeroExtent { width: u32, height: u32 },
    #[error(
        "triangle-pipeline batch has mixed target extents: {}x{} vs {}x{}",
        first.width, first.height, other.width, other.height
    )]
    MixedExtent {
        first: TriangleTargetExtent,
        other: TriangleTargetExtent,
    },
    #[error("exact triangle-pipeline submission wait failed: {0}")]
    ExactSubmissionWait(String),
    #[error(
        "triangle-pipeline completion callback was not observable after exact submission wait"
    )]
    CompletionCallbackNotObserved,
    #[error("triangle-pipeline readback failed: {0}")]
    Readback(String),
    #[error("shared device on {adapter:?} lacks the triangle pipeline's WebGPU default limits")]
    SharedDeviceLimits { adapter: String },
    #[error("presentation status reduction cannot index a {width}x{height} target in 24 bits")]
    PresentationStatusTooLarge { width: u32, height: u32 },
    #[error("presentation status readback ring is saturated; refused without blocking")]
    PresentationStatusRingBusy,
    /// Optional host replay limit. The reference renderer has no GPU upload pool.
    #[error("presentation replay needs {requested} upload bytes with a {cap}-byte cap")]
    PresentationUploadBudget { requested: u64, cap: u64 },
}
