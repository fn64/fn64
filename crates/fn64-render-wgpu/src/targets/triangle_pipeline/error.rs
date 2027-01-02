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
    #[error("packed RGBA16 target size overflows host addressing: {width}x{height}")]
    Rgba16TargetSizeOverflow { width: u32, height: u32 },
    #[error(
        "packed RGBA16 target exceeds one-dimensional compute dispatch limits: {width}x{height}"
    )]
    Rgba16TargetTooLarge { width: u32, height: u32 },
    #[error("packed RGBA16 target byte length mismatch: expected {expected}, got {actual}")]
    Rgba16TargetByteLength { expected: usize, actual: usize },
    #[error("compute triangle coverage batch is empty")]
    EmptyCoverageBatch,
    #[error("compute triangle coverage output size overflows")]
    CoverageSizeOverflow,
    #[error("compute triangle coverage batch exceeds device limits")]
    CoverageTooLarge,
    #[error("compute color target byte length mismatch: expected {expected}, got {actual}")]
    ComputeColorTargetLength { expected: usize, actual: usize },
    #[error("compute GPU timing requested but adapter {adapter:?} lacks timestamp queries")]
    TimestampQueryUnsupported { adapter: String },
    #[error(
        "compute color dispatch row band {first_row}+{row_count} exceeds target height {height}"
    )]
    ComputeColorDispatchRows {
        first_row: u32,
        row_count: u32,
        height: u32,
    },
    #[error(
        "compute color dispatch column band {first_column}+{column_count} exceeds target width {width}"
    )]
    ComputeColorDispatchColumns {
        first_column: u32,
        column_count: u32,
        width: u32,
    },
    #[error(
        "compute color batch {batch} TMEM sample failed at pixel {pixel} with status {status}"
    )]
    ComputeColorBatchTmemStatus {
        batch: usize,
        pixel: usize,
        status: u32,
    },
    #[error(
        "compute color status named state {state_index} outside {state_count} states at \
         dispatch {first_dispatch}"
    )]
    ComputeColorStatusState {
        first_dispatch: usize,
        state_index: u32,
        state_count: usize,
    },
    #[error(
        "compute color checkpoint #{checkpoint} ends at dispatch {dispatch_limit}, which \
         is not strictly after {previous} within the {dispatches}-dispatch chain"
    )]
    ComputeColorCheckpointOrder {
        checkpoint: usize,
        previous: usize,
        dispatch_limit: usize,
        dispatches: usize,
    },
    #[error(
        "compute color checkpoints end at dispatch {final_checkpoint}, not the chain's \
         final dispatch {dispatches}"
    )]
    ComputeColorCheckpointMissingFinal {
        final_checkpoint: usize,
        dispatches: usize,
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
