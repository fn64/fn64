//! Release-gate, certification, and private-evidence machinery for fn64.
//!
//! Everything here sits above the runtime boot seam in `fn64-boot-harness`:
//! committed VI boundaries, fixed-cycle release reports, release matrices,
//! private release series, platform certification, and the generated-runner
//! build/audit pipeline. The dependency arrow is one-way: this crate depends
//! on `fn64-boot-harness`, never the reverse.

mod certification_profile;
#[cfg(feature = "recomp-rs")]
mod generated_runner_build;
mod observation_evidence;
mod platform_certification;
#[cfg(feature = "recomp-rs")]
mod precompiled_admission;
mod private_fs;
mod private_input_admission;
mod private_release_series;
mod release_gate;
mod release_matrix;
mod release_program_build_receipt;
mod release_run_env;
mod render_evidence;
mod report_series;
mod unsupported_journal;

#[cfg(test)]
mod test_paths;

pub use certification_profile::{
    CertificationProfileError, CertificationProfileIdentity, CertificationRequirement,
    CertificationRequirementClass, CertificationRequirementRef, FullParityV1,
    FULL_PARITY_V1_DEFINITION_SHA256, FULL_PARITY_V1_SCHEMA,
};
#[cfg(feature = "recomp-rs")]
pub use generated_runner_build::{
    build_generated_runner_v1, parse_generated_runner_bootstrap_runtime_report_v1,
    parse_generated_runner_cpu_runtime_report_v1,
    parse_generated_runner_host_abi_runtime_report_v1, parse_generated_runner_pi_runtime_report_v1,
    parse_generated_runner_rdp_renderer_runtime_report_v1,
    parse_generated_runner_rsp_runtime_report_v1, parse_generated_runner_si_runtime_report_v1,
    parse_generated_runner_sp_runtime_report_v1, run_generated_runner_bootstrap_runtime_series_v1,
    run_generated_runner_cpu_runtime_series_v1, run_generated_runner_host_abi_runtime_series_v1,
    run_generated_runner_pi_runtime_series_v1, run_generated_runner_rdp_renderer_runtime_series_v1,
    run_generated_runner_rsp_runtime_series_v1, run_generated_runner_si_runtime_series_v1,
    run_generated_runner_sp_runtime_series_v1, BootstrapAttributedWriteV1,
    BootstrapMutationBatchV1, BootstrapWriterChannelV1, BootstrapWriterRuntimePrerequisiteV1,
    BootstrapWriterWatchedRangeV1, CpuWriterRuntimePrerequisiteV1, CpuWriterWatchedRangeV1,
    ExecutableImageGroupV1, GeneratedRunnerAdapterRoleV1, GeneratedRunnerBootstrapRuntimeReportV1,
    GeneratedRunnerBootstrapRuntimeSeriesEvidenceV1, GeneratedRunnerBuildError,
    GeneratedRunnerBuildEvidenceV1, GeneratedRunnerBuildIdentityV1, GeneratedRunnerBuildInputsV1,
    GeneratedRunnerCpuRuntimeReportV1, GeneratedRunnerCpuRuntimeSeriesEvidenceV1,
    GeneratedRunnerHostAbiRuntimeReportV1, GeneratedRunnerHostAbiRuntimeSeriesEvidenceV1,
    GeneratedRunnerLinkedIdentityV1, GeneratedRunnerPiRuntimeReportV1,
    GeneratedRunnerPiRuntimeSeriesEvidenceV1, GeneratedRunnerRdpRendererRuntimeReportV1,
    GeneratedRunnerRdpRendererRuntimeSeriesEvidenceV1, GeneratedRunnerRspRuntimeReportV1,
    GeneratedRunnerRspRuntimeSeriesEvidenceV1, GeneratedRunnerSiRuntimeReportV1,
    GeneratedRunnerSiRuntimeSeriesEvidenceV1, GeneratedRunnerSpRuntimeReportV1,
    GeneratedRunnerSpRuntimeSeriesEvidenceV1, GeneratedRunnerWriterAuditBundleEvidenceV1,
    GeneratedRunnerWriterAuditSessionV1, HostAbiWriterRuntimePrerequisiteV1,
    HostAbiWriterWatchedRangeV1, PiWriterRuntimePrerequisiteV1, PiWriterWatchedRangeV1,
    RdpRendererWriterRuntimePrerequisiteV1, RdpRendererWriterWatchedRangeV1,
    RspWriterRuntimePrerequisiteV1, RspWriterWatchedRangeV1, SiWriterRuntimePrerequisiteV1,
    SiWriterWatchedRangeV1, SpWriterRuntimePrerequisiteV1, SpWriterWatchedRangeV1,
    VerifiedGeneratedRunnerBootstrapRuntimeSeriesV1, VerifiedGeneratedRunnerBuildV1,
    VerifiedGeneratedRunnerCpuRuntimeSeriesV1, VerifiedGeneratedRunnerHostAbiRuntimeSeriesV1,
    VerifiedGeneratedRunnerPiRuntimeSeriesV1, VerifiedGeneratedRunnerRdpRendererRuntimeSeriesV1,
    VerifiedGeneratedRunnerRspRuntimeSeriesV1, VerifiedGeneratedRunnerSiRuntimeSeriesV1,
    VerifiedGeneratedRunnerSpRuntimeSeriesV1, VerifiedGeneratedRunnerWriterAuditBundleV1,
    GENERATED_RUNNER_BOOTSTRAP_RUNTIME_ARGUMENT_V1,
    GENERATED_RUNNER_BOOTSTRAP_RUNTIME_NONCE_ENV_V1,
    GENERATED_RUNNER_BOOTSTRAP_RUNTIME_REPORT_PREFIX_V1,
    GENERATED_RUNNER_BOOTSTRAP_RUNTIME_REPORT_SCHEMA_V1,
    GENERATED_RUNNER_BUILD_IDENTITY_ARGUMENT_V1, GENERATED_RUNNER_BUILD_IDENTITY_PREFIX_V1,
    GENERATED_RUNNER_BUILD_IDENTITY_SCHEMA_V2, GENERATED_RUNNER_BUILD_IDENTITY_SCHEMA_V3,
    GENERATED_RUNNER_CPU_RUNTIME_ARGUMENT_V1, GENERATED_RUNNER_CPU_RUNTIME_NONCE_ENV_V1,
    GENERATED_RUNNER_CPU_RUNTIME_REPORT_PREFIX_V1, GENERATED_RUNNER_CPU_RUNTIME_REPORT_SCHEMA_V1,
    GENERATED_RUNNER_HOST_ABI_RUNTIME_ARGUMENT_V1, GENERATED_RUNNER_HOST_ABI_RUNTIME_NONCE_ENV_V1,
    GENERATED_RUNNER_HOST_ABI_RUNTIME_REPORT_PREFIX_V1,
    GENERATED_RUNNER_HOST_ABI_RUNTIME_REPORT_SCHEMA_V1, GENERATED_RUNNER_PI_RUNTIME_ARGUMENT_V1,
    GENERATED_RUNNER_PI_RUNTIME_NONCE_ENV_V1, GENERATED_RUNNER_PI_RUNTIME_REPORT_PREFIX_V1,
    GENERATED_RUNNER_PI_RUNTIME_REPORT_SCHEMA_V1,
    GENERATED_RUNNER_RDP_RENDERER_RUNTIME_ARGUMENT_V1,
    GENERATED_RUNNER_RDP_RENDERER_RUNTIME_NONCE_ENV_V1,
    GENERATED_RUNNER_RDP_RENDERER_RUNTIME_REPORT_PREFIX_V1,
    GENERATED_RUNNER_RDP_RENDERER_RUNTIME_REPORT_SCHEMA_V1,
    GENERATED_RUNNER_RSP_RUNTIME_ARGUMENT_V1, GENERATED_RUNNER_RSP_RUNTIME_NONCE_ENV_V1,
    GENERATED_RUNNER_RSP_RUNTIME_REPORT_PREFIX_V1, GENERATED_RUNNER_RSP_RUNTIME_REPORT_SCHEMA_V1,
    GENERATED_RUNNER_SI_RUNTIME_ARGUMENT_V1, GENERATED_RUNNER_SI_RUNTIME_NONCE_ENV_V1,
    GENERATED_RUNNER_SI_RUNTIME_REPORT_PREFIX_V1, GENERATED_RUNNER_SI_RUNTIME_REPORT_SCHEMA_V1,
    GENERATED_RUNNER_SP_RUNTIME_ARGUMENT_V1, GENERATED_RUNNER_SP_RUNTIME_NONCE_ENV_V1,
    GENERATED_RUNNER_SP_RUNTIME_REPORT_PREFIX_V1, GENERATED_RUNNER_SP_RUNTIME_REPORT_SCHEMA_V1,
    VERIFIED_GENERATED_RUNNER_BOOTSTRAP_SERIES_SCHEMA_V1,
    VERIFIED_GENERATED_RUNNER_BUILD_SCHEMA_V2, VERIFIED_GENERATED_RUNNER_BUILD_SCHEMA_V3,
    VERIFIED_GENERATED_RUNNER_BUILD_SCHEMA_V4, VERIFIED_GENERATED_RUNNER_BUILD_SCHEMA_V5,
    VERIFIED_GENERATED_RUNNER_CPU_SERIES_SCHEMA_V1,
    VERIFIED_GENERATED_RUNNER_HOST_ABI_SERIES_SCHEMA_V1,
    VERIFIED_GENERATED_RUNNER_PI_SERIES_SCHEMA_V1,
    VERIFIED_GENERATED_RUNNER_RDP_RENDERER_SERIES_SCHEMA_V1,
    VERIFIED_GENERATED_RUNNER_RSP_SERIES_SCHEMA_V1, VERIFIED_GENERATED_RUNNER_SI_SERIES_SCHEMA_V1,
    VERIFIED_GENERATED_RUNNER_SP_SERIES_SCHEMA_V1,
    VERIFIED_GENERATED_RUNNER_WRITER_AUDIT_BUNDLE_SCHEMA_V1, WRITER_AUDIT_BOOTSTRAP_COMPLETED_V1,
    WRITER_AUDIT_CPU_COMPLETED_V1, WRITER_AUDIT_HOST_ABI_COMPLETED_V1,
    WRITER_AUDIT_PI_COMPLETED_V1, WRITER_AUDIT_RDP_RENDERER_COMPLETED_V1,
    WRITER_AUDIT_RSP_COMPLETED_V1, WRITER_AUDIT_SI_COMPLETED_V1, WRITER_AUDIT_SP_COMPLETED_V1,
};
pub use observation_evidence::{
    FramebufferObservationFormat, FramebufferObservationGeometry, FramebufferObservationSource,
    LiveReferenceFramebufferEvidence, LiveReleaseGateObservationExt, MemoryObservationGeometry,
    ObservationEvidenceError, ReleaseObservationGeometry,
};
pub use platform_certification::{
    emit_rt64_platform_child_identity, run_rt64_platform_case_series, PlatformCertificationError,
    PreflightedRt64PlatformCase, Rt64PlatformCase, Rt64PlatformTarget,
    VerifiedRt64PlatformCaseAuthority, VerifiedRt64PlatformCaseSeries,
    RT64_PLATFORM_CHILD_IDENTITY_SCHEMA, VERIFIED_RT64_PLATFORM_CASE_AUTHORITY_SCHEMA,
};
#[cfg(feature = "recomp-rs")]
pub use precompiled_admission::verify_precompiled_words;
pub use private_input_admission::{
    load_private_f3dzex2_characterization_input, PrivateF3dzex2CharacterizationError,
    VerifiedPrivateF3dzex2CharacterizationInput,
};
pub use private_release_series::{
    load_private_release_run_contract, run_private_release_series,
    run_synthetic_native_private_release_series, verify_private_release_series,
    verify_private_release_series_with_runner,
    verify_repository_synthetic_private_release_run_contract, PrivateArtifactIdentity,
    PrivateChildCommand, PrivateEnvironmentEntry, PrivateFileIdentity, PrivateReleaseRunContract,
    PrivateReleaseSeriesError, PrivateReleaseSeriesReceipt, PrivateReleaseSeriesRun,
    VerifiedPrivateReleaseRunContract, VerifiedPrivateReleaseSeries,
    PRIVATE_RELEASE_RUN_CONTRACT_SCHEMA, PRIVATE_RELEASE_SERIES_COUNT,
    PRIVATE_RELEASE_SERIES_RECEIPT_SCHEMA, RELEASE_MICROCODE_DATA_PATH_ENV,
    RELEASE_MICROCODE_TEXT_PATH_ENV, REPOSITORY_SYNTHETIC_NATIVE_RELEASE_SCENARIO,
    REPOSITORY_SYNTHETIC_RELEASE_CYCLE, REPOSITORY_SYNTHETIC_RELEASE_INPUT_BYTES,
    REPOSITORY_SYNTHETIC_RELEASE_MANIFEST_BYTES, REPOSITORY_SYNTHETIC_RELEASE_READINESS_BYTES,
    REPOSITORY_SYNTHETIC_RELEASE_SCENARIO,
};
pub use release_gate::{
    operational_state_component_digests_v1, ArtifactDigest, ArtifactKind, ClosureGate, ClosurePath,
    ClosurePathStatus, DeterministicDigest, ExecutionDestinationCountEvidence,
    ExecutionDestinationEventEvidence, ExecutionDestinationEvidence, ExecutionDestinationSource,
    FixedCycleDigestGate, GateError, LiveReleaseGate, OperationalStateComponentDigestsV1,
    ReleaseExecutionDestination, ReleaseGateReport, ReleaseMicrocodeFamily, ReleaseRomByteOrder,
    ReleaseRomClass, ReleaseRomEvidence, ReleaseRomInput, ReleaseTvRegion, ReleaseTvStandard,
    RspRdpEvidence, RspRdpObservationEventEvidence, RspRdpObservationKindEvidence,
    UnsupportedEvent, UnsupportedInstrumentationEvidence, LIVE_CONTROLLER_OPERATION_CLOSURE_PATHS,
    LIVE_MINIMUM_CLOSURE_PATHS, LIVE_SAVE_OPERATION_CLOSURE_PATHS,
    OPERATIONAL_STATE_COMPONENT_DIGEST_SCHEMA_V1,
};
#[cfg(feature = "recomp-rs")]
pub use release_gate::{
    operational_thread_publication_digests_v1, operational_thread_publication_digests_v2,
    OperationalThreadPublicationDigestErrorV1, OperationalThreadPublicationDigestsV1,
    OperationalThreadPublicationDigestsV2, OPERATIONAL_THREAD_PUBLICATION_DIGEST_SCHEMA_V1,
    OPERATIONAL_THREAD_PUBLICATION_DIGEST_SCHEMA_V2,
};
pub use release_matrix::{
    verify_release_matrix, verify_release_matrix_with_platform_series,
    verify_release_matrix_with_private_and_platform_series,
    verify_release_matrix_with_private_series, CertificationRequirementAssignment,
    ControllerFeature, IncompleteReleaseMatrix, MicrocodeFeature, PresentationBoundaryEvidence,
    ProgramFeature, ReleaseMatrixCoverage, ReleaseMatrixError, ReleaseMatrixManifest,
    ReleaseMatrixScenario, ReleaseMatrixVerification, ReleasePlatform, RendererFeature,
    RspRdpMechanismFeature, SaveFeature, VerifiedMatrixScenario, VerifiedReleaseMatrix,
    VerifiedRomClassAuthority, INCOMPLETE_RELEASE_MATRIX_SCHEMA, RELEASE_MATRIX_MAX_SCENARIOS,
    RELEASE_MATRIX_REPORT_COUNT, RELEASE_MATRIX_SCHEMA, VERIFIED_RELEASE_MATRIX_SCHEMA,
    VERIFIED_ROM_CLASS_AUTHORITY_SCHEMA,
};
pub use release_program_build_receipt::{
    materialize_release_program_build_receipt, MaterializedReleaseProgramBuildReceipt,
    NativeArchiveReceiptInput, ReleaseProgramBuildReceiptError, ReleaseProgramBuildReceiptInput,
};
pub use release_run_env::{
    release_run_environment_from_process, release_run_environment_from_process_with_oot_aliases,
    ReleaseRunEnvironment, ReleaseRunEnvironmentError, RELEASE_GATE_CYCLE_ENV, RELEASE_REPORT_ENV,
    RELEASE_ROM_CLASS_ENV, RELEASE_RUN_EVENT_SHA256_ENV,
};
pub use render_evidence::{
    LiveReleaseGateRenderExt, LiveRenderEvidence, RenderCaptureStage, RenderEvidenceError,
    RenderPixelFormat,
};
pub use report_series::{
    verify_release_evidence_series, verify_release_report_series, ReportSeriesError,
    VerifiedReportSeries,
};
pub use unsupported_journal::{
    parse_unsupported_journal, verify_release_report_journal, ParsedUnsupportedJournal,
    ParsedUnsupportedJournalEvent, UnsupportedJournalCompletion, UnsupportedJournalError,
};


/// Diagnostics-only search for a scheduler quiescence boundary at or after a
/// requested guest-cycle floor. This does not own a release gate or report
/// path; callers must use the returned cycle in a separate release run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuiescentDiscovery {
    floor: u64,
}

impl QuiescentDiscovery {
    pub const fn floor(self) -> u64 {
        self.floor
    }

    pub const fn matches(self, decision: DrainDecision, cycle: u64) -> bool {
        matches!(decision, DrainDecision::AdvanceField) && cycle >= self.floor
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuiescentDiscoveryError {
    #[error(
        "OOT_RELEASE_DISCOVER_QUIESCENT_AFTER must be an unsigned guest cycle, got {0:?}"
    )]
    InvalidFloor(String),
    #[error(
        "OOT_RELEASE_DISCOVER_QUIESCENT_AFTER cannot be combined with OOT_RELEASE_GATE_CYCLE or OOT_RELEASE_REPORT"
    )]
    ConflictsWithReleaseGate,
}

/// Parse diagnostics mode without consulting ambient process state, keeping
/// its conflict and boundary predicates unit-testable.
pub fn parse_quiescent_discovery(
    discovery_floor: Option<&str>,
    release_gate_cycle: Option<&str>,
    release_report_present: bool,
) -> Result<Option<QuiescentDiscovery>, QuiescentDiscoveryError> {
    let Some(raw) = discovery_floor else {
        return Ok(None);
    };
    if release_gate_cycle.is_some() || release_report_present {
        return Err(QuiescentDiscoveryError::ConflictsWithReleaseGate);
    }
    let floor = raw
        .parse::<u64>()
        .map_err(|_| QuiescentDiscoveryError::InvalidFloor(raw.to_owned()))?;
    Ok(Some(QuiescentDiscovery { floor }))
}

/// How execution reached an observed guest cycle. Release presentation
/// evidence is admissible only on the host-advance edge, after device events
/// are committed and before any thread they woke can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseCycleArrival {
    HostAdvanceCommitted,
    InstructionCheckpoint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationReleaseBoundary {
    cycle: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseViEdgeError {
    #[error("next VI edge {next_vi} must be later than current guest cycle {current}")]
    NonMonotonic { current: u64, next_vi: u64 },
    #[error("release gate cycle {gate} is not a scheduled VI edge; next VI edge is {next_vi}")]
    GateBeforeNextVi { gate: u64, next_vi: u64 },
}

/// Select the device fabric's next VI edge without manufacturing an arbitrary
/// clamped host deadline. A later gate waits through ordinary VI edges; a gate
/// before the authoritative next edge is impossible and fails closed.
pub const fn select_release_vi_edge(
    current: u64,
    next_vi: u64,
    release_gate: Option<u64>,
) -> Result<u64, ReleaseViEdgeError> {
    if next_vi <= current {
        return Err(ReleaseViEdgeError::NonMonotonic { current, next_vi });
    }
    if let Some(gate) = release_gate {
        if gate < next_vi {
            return Err(ReleaseViEdgeError::GateBeforeNextVi { gate, next_vi });
        }
    }
    Ok(next_vi)
}

/// Opaque proof that the host committed the device fabric's exact scheduled VI
/// edge and has not resumed a guest thread since. Device, executor-control,
/// ABI HostState, executable-program, host-platform, and renderer evidence are
/// frozen at that edge, so later host input or configuration cannot silently
/// move the report environment or DeviceState artifact. Public callers can
/// move this value into a live release capture but cannot construct it.
#[derive(Debug)]
pub struct CommittedViBoundary {
    cycle: u64,
    resume_epoch: u64,
    trace_events: usize,
    device_trace_events: usize,
    save_operation_events: usize,
    controller_operation_events: usize,
    rsp_rdp_observations: Vec<fn64_abi::RspRdpObservationEvent>,
    native_execution_destinations: Vec<fn64_abi::NativeExecutionDestinationEvent>,
    #[cfg(feature = "recomp-rs")]
    function_execution_destinations:
        Vec<fn64_abi::recompiled::FunctionExecutionDestinationObservation>,
    #[cfg(feature = "recomp-rs")]
    block_execution_destinations: Vec<fn64_cpu_runtime::ExecutionDestinationObservation>,
    device_snapshot: fn64_runtime::DeviceEvidenceSnapshot,
    executor_snapshot: fn64_runtime::ExecutorControlEvidenceSnapshot,
    host_snapshot: fn64_abi::AbiHostEvidenceSnapshot,
    program_snapshot: ProgramEvidenceSnapshot,
    platform: ReleaseHostPlatform,
    windows_version: Option<ReleaseWindowsVersionEvidence>,
    render_snapshot: fn64_abi::RenderEnvironmentEvidenceSnapshot,
    fixed_cycle: FrozenFixedCycleObservations,
}

/// Raw observation channels copied while the committed VI edge owns the
/// single-threaded guest/device boundary. Production report construction
/// consumes these bytes; a boot host cannot substitute a later memory image
/// or extend an audio/trace history after the edge.
#[derive(Debug, Clone)]
pub(crate) struct FrozenFixedCycleObservations {
    pub(crate) physical_rdram_logical: Option<Vec<u8>>,
    pub(crate) audio_pcm_s16le: Option<Vec<u8>>,
    pub(crate) trace: Vec<fn64_runtime::TraceEvent>,
    pub(crate) device_trace: Vec<fn64_runtime::DeviceTraceEvent>,
    pub(crate) save_operations: Vec<fn64_runtime::SaveOperationEvent>,
    pub(crate) controller_operations: Vec<fn64_runtime::ControllerOperationEvent>,
    pub(crate) unsupported_events: Vec<fn64_runtime::UnsupportedEvent>,
}

/// Exact host target on which a fixed-cycle report was produced.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseHostPlatform {
    MacosArm64,
    LinuxX86_64,
    WindowsX86_64,
}

/// Family derived from the native Windows product type and kernel build.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseWindowsFamily {
    Windows10,
    Windows11,
    WindowsServer,
}

/// Product class returned by the native Windows version query.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseWindowsProductType {
    Workstation,
    Server,
}

impl TryFrom<u8> for ReleaseWindowsProductType {
    type Error = u8;

    fn try_from(product_type: u8) -> Result<Self, Self::Error> {
        // OSVERSIONINFOEXW.wProductType (Microsoft Learn).
        match product_type {
            1 => Ok(Self::Workstation),
            3 => Ok(Self::Server),
            other => Err(other),
        }
    }
}

/// Exact native Windows version bound to one committed release boundary.
///
/// Host-source provenance: Microsoft Learn's public `OSVERSIONINFOEXW` and
/// `RtlGetVersion` documentation define the native layout/query and
/// product types; the Windows release-health tables identify Windows 10 RTM as
/// build 10240 and Windows 11 21H2 as build 22000; the OEM deployment guide
/// identifies `HKLM\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\UBR` as
/// the Windows build revision.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct ReleaseWindowsVersionEvidence {
    pub family: ReleaseWindowsFamily,
    pub major: u32,
    pub minor: u32,
    pub build: u32,
    pub update_build_revision: u32,
    pub product_type: ReleaseWindowsProductType,
}

impl ReleaseWindowsVersionEvidence {
    pub const WINDOWS_11_FIRST_BUILD: u32 = 22_000;
    pub const WINDOWS_10_FIRST_BUILD: u32 = 10_240;

    /// Classify native workstation version components.
    pub fn from_native_workstation(
        major: u32,
        minor: u32,
        build: u32,
        update_build_revision: u32,
    ) -> Result<Self, &'static str> {
        Self::from_native(
            ReleaseWindowsProductType::Workstation,
            major,
            minor,
            build,
            update_build_revision,
        )
    }

    fn from_native(
        product_type: ReleaseWindowsProductType,
        major: u32,
        minor: u32,
        build: u32,
        update_build_revision: u32,
    ) -> Result<Self, &'static str> {
        if major != 10 || minor != 0 {
            return Err("Windows release evidence requires native version 10.0");
        }
        if build < Self::WINDOWS_10_FIRST_BUILD {
            return Err("Windows release evidence predates Windows 10 build 10240");
        }
        let family = match product_type {
            ReleaseWindowsProductType::Server => ReleaseWindowsFamily::WindowsServer,
            ReleaseWindowsProductType::Workstation if build >= Self::WINDOWS_11_FIRST_BUILD => {
                ReleaseWindowsFamily::Windows11
            }
            ReleaseWindowsProductType::Workstation => ReleaseWindowsFamily::Windows10,
        };
        Ok(Self {
            family,
            major,
            minor,
            build,
            update_build_revision,
            product_type,
        })
    }

    pub fn verify(self) -> Result<(), &'static str> {
        if Self::from_native(
            self.product_type,
            self.major,
            self.minor,
            self.build,
            self.update_build_revision,
        ) == Ok(self)
        {
            Ok(())
        } else {
            Err("Windows family does not match its native product type and version/build evidence")
        }
    }
}

fn push_host(
    wire: &mut Vec<u8>,
    platform: ReleaseHostPlatform,
    windows_version: Option<ReleaseWindowsVersionEvidence>,
) {
    wire.push(match platform {
        ReleaseHostPlatform::MacosArm64 => 0,
        ReleaseHostPlatform::LinuxX86_64 => 1,
        ReleaseHostPlatform::WindowsX86_64 => 2,
    });
    match windows_version {
        None => wire.push(0),
        Some(version) => {
            wire.push(1);
            wire.push(match version.family {
                ReleaseWindowsFamily::Windows10 => 0,
                ReleaseWindowsFamily::Windows11 => 1,
                ReleaseWindowsFamily::WindowsServer => 2,
            });
            wire.extend_from_slice(&version.major.to_be_bytes());
            wire.extend_from_slice(&version.minor.to_be_bytes());
            wire.extend_from_slice(&version.build.to_be_bytes());
            wire.extend_from_slice(&version.update_build_revision.to_be_bytes());
            wire.push(match version.product_type {
                ReleaseWindowsProductType::Workstation => 0,
                ReleaseWindowsProductType::Server => 1,
            });
        }
    }
}

/// Exact controller/accessory identity of one physical N64 port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseControllerPort {
    StandardControllerNoPak,
    StandardControllerControllerPak,
    StandardControllerRumblePak,
    StandardControllerTransferPak,
    VoiceRecognitionUnit,
    Absent,
}

/// Exact cartridge-mounted save hardware at the committed boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseCartridgeSave {
    NoCartridgeSave,
    Eeprom4k,
    Eeprom16k,
    Sram32Kib,
    FlashRam128Kib,
}

/// Graphics-microcode execution policy actually registered with the ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseGraphicsExecutionPolicy {
    HleOptimized,
    LleAccuracy,
}

/// Concrete graphics API that produced an RT64 release image.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseGraphicsApi {
    D3d12,
    Vulkan,
    Metal,
}

/// Concrete registered renderer state, self-reported by the owned backend.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReleaseRendererEvidence {
    Reference {
        execution_policy: ReleaseGraphicsExecutionPolicy,
        tv_type: ReleaseTvStandard,
    },
    Rt64 {
        execution_policy: ReleaseGraphicsExecutionPolicy,
        tv_type: ReleaseTvStandard,
        graphics_api: ReleaseGraphicsApi,
        backend_identity: String,
        source_authoritative: bool,
        settings_sha256: String,
        replacement_packs_active: bool,
    },
}

/// Audio-task executor selected before guest task admission.
///
/// The translated identity binds the exact host artifact selected by the
/// owner, but it does not prove that artifact implements the live RSP IMEM
/// image. Release evidence therefore admits only [`Self::LleAccuracy`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReleaseAudioTaskExecutionPolicy {
    Unconfigured,
    Translated { artifact_sha256: String },
    LleAccuracy,
    DiagnosticSkip,
}

impl ReleaseRendererEvidence {
    pub const fn tv_type(&self) -> ReleaseTvStandard {
        match self {
            Self::Reference { tv_type, .. } | Self::Rt64 { tv_type, .. } => *tv_type,
        }
    }
}

/// Host environment observed from owners frozen at one committed VI edge.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseEnvironmentEvidence {
    pub platform: ReleaseHostPlatform,
    /// Present exactly on Windows. The report schema rejects both a missing
    /// Windows version and a version attached to a non-Windows platform.
    pub windows_version: Option<ReleaseWindowsVersionEvidence>,
    pub controller_ports: [ReleaseControllerPort; 4],
    pub cartridge_save: ReleaseCartridgeSave,
    pub audio_task_execution: ReleaseAudioTaskExecutionPolicy,
    pub renderer: ReleaseRendererEvidence,
}

pub(crate) const fn release_host_platform() -> Option<ReleaseHostPlatform> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(ReleaseHostPlatform::MacosArm64)
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(ReleaseHostPlatform::LinuxX86_64)
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some(ReleaseHostPlatform::WindowsX86_64)
    } else {
        None
    }
}

pub(crate) fn release_host_identity(
) -> Result<(ReleaseHostPlatform, Option<ReleaseWindowsVersionEvidence>), ViBoundaryError> {
    let platform = release_host_platform().ok_or(ViBoundaryError::UnsupportedReleasePlatform {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
    })?;
    #[cfg(target_os = "windows")]
    {
        let version = windows_native_version()
            .map_err(|error| ViBoundaryError::UnsupportedWindowsVersion {
                detail: error.to_string(),
            })?;
        Ok((platform, Some(version)))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok((platform, None))
    }
}

#[cfg(test)]
pub(crate) fn test_release_windows_version() -> Option<ReleaseWindowsVersionEvidence> {
    #[cfg(target_os = "windows")]
    {
        Some(
            ReleaseWindowsVersionEvidence::from_native_workstation(10, 0, 19_045, 0)
                .expect("fixed test Windows identity is valid"),
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug, thiserror::Error)]
enum WindowsNativeVersionError {
    #[error("GetModuleHandleW could not resolve ntdll.dll")]
    NtdllModuleUnresolved,
    #[error("Wine compatibility-layer hosts cannot produce Windows release evidence")]
    WineDetected,
    #[error("RtlGetVersion failed with NTSTATUS {status:#010x}")]
    RtlGetVersionFailed { status: i32 },
    #[error("unsupported Windows product type {product_type}")]
    UnsupportedProductType { product_type: u8 },
    #[error("Windows CurrentVersion UBR query failed: status={status}, type={value_type}, bytes={bytes}")]
    UbrQueryFailed {
        status: i32,
        value_type: u32,
        bytes: u32,
    },
    #[error("{0}")]
    Classify(&'static str),
}

#[cfg(target_os = "windows")]
fn windows_native_version() -> Result<ReleaseWindowsVersionEvidence, WindowsNativeVersionError> {
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    const ERROR_SUCCESS: i32 = 0;

    #[repr(C)]
    struct OsVersionInfoExW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform_id: u32,
        service_pack: [u16; 128],
        service_pack_major: u16,
        service_pack_minor: u16,
        suite_mask: u16,
        product_type: u8,
        reserved: u8,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(version: *mut OsVersionInfoExW) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(module_name: *const u16) -> isize;
        fn GetProcAddress(module: isize, procedure_name: *const u8) -> *const std::ffi::c_void;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            value_type: *mut u32,
            data: *mut std::ffi::c_void,
            data_size: *mut u32,
        ) -> i32;
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let ntdll = wide("ntdll.dll");
    // SAFETY: both arguments are immutable NUL-terminated strings and the
    // returned module handle is inspected only for one exported symbol.
    let ntdll_module = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
    if ntdll_module == 0 {
        return Err(WindowsNativeVersionError::NtdllModuleUnresolved);
    }
    // fn64's host policy rejects the conventional Wine marker documented by
    // WineHQ as an ntdll `wine_get_version` export. This is deliberately not a
    // claim that absence of the marker attests every compatibility layer away.
    let wine_symbol = b"wine_get_version\0";
    // SAFETY: `ntdll_module` came from GetModuleHandleW and the procedure name
    // is NUL-terminated for the duration of the lookup.
    if !unsafe { GetProcAddress(ntdll_module, wine_symbol.as_ptr()) }.is_null() {
        return Err(WindowsNativeVersionError::WineDetected);
    }

    let mut version = OsVersionInfoExW {
        size: std::mem::size_of::<OsVersionInfoExW>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform_id: 0,
        service_pack: [0; 128],
        service_pack_major: 0,
        service_pack_minor: 0,
        suite_mask: 0,
        product_type: 0,
        reserved: 0,
    };
    // SAFETY: `version` has the documented RTL_OSVERSIONINFOEXW layout and
    // remains exclusively borrowed for the duration of the native query.
    let status = unsafe { RtlGetVersion(&mut version) };
    if status < 0 {
        return Err(WindowsNativeVersionError::RtlGetVersionFailed { status });
    }
    let product_type =
        ReleaseWindowsProductType::try_from(version.product_type).map_err(|product_type| {
            WindowsNativeVersionError::UnsupportedProductType { product_type }
        })?;
    let current_version_key = wide("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let ubr_name = wide("UBR");
    let mut ubr = 0u32;
    let mut ubr_type = 0u32;
    let mut ubr_size = std::mem::size_of::<u32>() as u32;
    // SAFETY: all pointers name live, correctly sized storage; RegGetValueW
    // receives the fixed machine-wide CurrentVersion key and DWORD-only flag.
    let ubr_status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            current_version_key.as_ptr(),
            ubr_name.as_ptr(),
            RRF_RT_REG_DWORD,
            &mut ubr_type,
            (&mut ubr as *mut u32).cast(),
            &mut ubr_size,
        )
    };
    if ubr_status != ERROR_SUCCESS || ubr_type != 4 || ubr_size != std::mem::size_of::<u32>() as u32
    {
        return Err(WindowsNativeVersionError::UbrQueryFailed {
            status: ubr_status,
            value_type: ubr_type,
            bytes: ubr_size,
        });
    }
    ReleaseWindowsVersionEvidence::from_native(
        product_type,
        version.major,
        version.minor,
        version.build,
        ubr,
    )
    .map_err(WindowsNativeVersionError::Classify)
}

/// Stable, pointer-free identity supplied by the build that owns a native
/// recompiled-program archive.
///
/// The bytes are intentionally opaque to this crate. The supplying build must
/// derive them from the exact linked archive set under a domain-separated
/// canonical wire; a function address or a hash of host pointer values is not
/// an artifact identity. Filesystem paths and timestamps are never fields in
/// release evidence, while any such metadata embedded in an archive remains
/// part of that archive's identity and may honestly cause build-to-build drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NativeProgramArtifactIdentity([u8; 32]);

impl NativeProgramArtifactIdentity {
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn bytes(self) -> [u8; 32] {
        self.0
    }

    pub fn from_hex(value: &str) -> Result<Self, NativeProgramIdentityError> {
        if value.len() != 64 {
            return Err(NativeProgramIdentityError::WrongLength(value.len()));
        }
        let mut bytes = [0u8; 32];
        for (index, chunk) in value.as_bytes().chunks_exact(2).enumerate() {
            let high = decode_hex_nibble(chunk[0])
                .ok_or(NativeProgramIdentityError::InvalidHex { index: index * 2 })?;
            let low =
                decode_hex_nibble(chunk[1]).ok_or(NativeProgramIdentityError::InvalidHex {
                    index: index * 2 + 1,
                })?;
            bytes[index] = (high << 4) | low;
        }
        Ok(Self(bytes))
    }
}

const fn decode_hex_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NativeProgramIdentityError {
    #[error(
        "native program artifact identity has {0} hexadecimal characters; expected 64"
    )]
    WrongLength(usize),
    #[error(
        "native program artifact identity contains non-lowercase-hex data at character {index}"
    )]
    InvalidHex { index: usize },
}

/// Host declaration of the executable-program class committed at a VI edge.
/// `NoProgram` is reserved for synthetic fixtures or hosts that truly execute
/// no recompiled program. Native/C release hosts must supply the exact identity
/// of their linked generated-code archive set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseProgramDescriptor {
    NoProgram,
    NativeArchive(NativeProgramArtifactIdentity),
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Program-owner contribution to a fixed-cycle DeviceState artifact.
pub enum ProgramEvidenceSnapshot {
    NoProgram,
    UnidentifiedNativeProgram,
    IdentifiedNativeArchive(NativeProgramArtifactIdentity),
    #[cfg(feature = "recomp-rs")]
    TypedRust(fn64_abi::recompiled::RecompiledProgramEvidenceSnapshot),
}

/// Append-only execution histories frozen with the committed VI boundary.
/// Program evidence selects exactly one authoritative stream at report time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrozenExecutionDestinations {
    pub(crate) native: Vec<fn64_abi::NativeExecutionDestinationEvent>,
    #[cfg(feature = "recomp-rs")]
    pub(crate) function: Vec<fn64_abi::recompiled::FunctionExecutionDestinationObservation>,
    #[cfg(feature = "recomp-rs")]
    pub(crate) block: Vec<fn64_cpu_runtime::ExecutionDestinationObservation>,
}

#[cfg(feature = "recomp-rs")]
fn copy_function_destinations_for_program(
    program: &ProgramEvidenceSnapshot,
) -> Vec<fn64_abi::recompiled::FunctionExecutionDestinationObservation> {
    if matches!(
        program,
        ProgramEvidenceSnapshot::TypedRust(
            fn64_abi::recompiled::RecompiledProgramEvidenceSnapshot::Function { .. }
        )
    ) {
        // The ABI copy is also the observation-schema capability check. An
        // identity-only legacy install traps here instead of yielding release
        // evidence from a potentially incomplete entry stream.
        fn64_abi::recompiled::copy_function_execution_destinations()
    } else {
        Vec::new()
    }
}

type CommittedEvidence = (
    fn64_runtime::DeviceEvidenceSnapshot,
    fn64_runtime::ExecutorControlEvidenceSnapshot,
    fn64_abi::AbiHostEvidenceSnapshot,
    ProgramEvidenceSnapshot,
    FrozenExecutionDestinations,
    Vec<fn64_abi::RspRdpObservationEvent>,
    ReleaseHostPlatform,
    Option<ReleaseWindowsVersionEvidence>,
    fn64_abi::RenderEnvironmentEvidenceSnapshot,
    FrozenFixedCycleObservations,
);

fn capture_program_evidence(
    descriptor: Option<ReleaseProgramDescriptor>,
) -> ProgramEvidenceSnapshot {
    #[cfg(feature = "recomp-rs")]
    {
        if let Some(program) = fn64_abi::recompiled::recompiled_program_evidence_snapshot() {
            assert!(
                !matches!(descriptor, Some(ReleaseProgramDescriptor::NativeArchive(_))),
                "release program descriptor names a native archive while a typed-Rust recompiled program is installed"
            );
            return ProgramEvidenceSnapshot::TypedRust(program);
        }
    }
    match descriptor {
        None => ProgramEvidenceSnapshot::UnidentifiedNativeProgram,
        Some(ReleaseProgramDescriptor::NoProgram) => ProgramEvidenceSnapshot::NoProgram,
        Some(ReleaseProgramDescriptor::NativeArchive(identity)) => {
            ProgramEvidenceSnapshot::IdentifiedNativeArchive(identity)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViBoundaryError {
    #[error("device fabric has no scheduled VI edge")]
    ViNotScheduled,
    #[error("requested VI edge {expected} does not match scheduled edge {scheduled}")]
    WrongScheduledCycle {
        expected: u64,
        scheduled: u64,
    },
    #[error("scheduled VI edge {scheduled} must be later than current cycle {current}")]
    NonMonotonic {
        current: u64,
        scheduled: u64,
    },
    #[error("VI edge commit reached cycle {observed}, expected {expected}")]
    WrongCommittedCycle {
        expected: u64,
        observed: u64,
    },
    #[error("device trace contains no VI interrupt committed at cycle {cycle}")]
    MissingViInterrupt {
        cycle: u64,
    },
    #[error("guest, device, or save trace advanced after the committed VI boundary")]
    GuestStateAdvanced,
    #[error("fixed-cycle release evidence has no closed platform identity for {os}/{arch}")]
    UnsupportedReleasePlatform {
        os: &'static str,
        arch: &'static str,
    },
    #[error("fixed-cycle Windows identity is unsupported: {detail}")]
    UnsupportedWindowsVersion {
        detail: String,
    },
}

pub fn commit_scheduled_vi_boundary(
    expected_cycle: u64,
) -> Result<CommittedViBoundary, ViBoundaryError> {
    commit_scheduled_vi_boundary_inner(expected_cycle, None)
}

/// Commit an exact VI edge with an explicit native/no-program declaration.
///
/// Native/C release hosts must use `NativeArchive`; `NoProgram` is an explicit
/// assertion that no recompiled executable participates in the scenario. The
/// legacy [`commit_scheduled_vi_boundary`] API remains available for ordinary
/// observation, but its unidentified-native marker is rejected by live release
/// capture.
pub fn commit_scheduled_vi_boundary_with_program(
    expected_cycle: u64,
    descriptor: ReleaseProgramDescriptor,
) -> Result<CommittedViBoundary, ViBoundaryError> {
    commit_scheduled_vi_boundary_inner(expected_cycle, Some(descriptor))
}

fn commit_scheduled_vi_boundary_inner(
    expected_cycle: u64,
    descriptor: Option<ReleaseProgramDescriptor>,
) -> Result<CommittedViBoundary, ViBoundaryError> {
    let (platform, windows_version) = release_host_identity()?;
    let current = fn64_abi::sim_time();
    let scheduled = fn64_abi::next_vi_deadline().ok_or(ViBoundaryError::ViNotScheduled)?;
    if scheduled != expected_cycle {
        return Err(ViBoundaryError::WrongScheduledCycle {
            expected: expected_cycle,
            scheduled,
        });
    }
    if scheduled <= current {
        return Err(ViBoundaryError::NonMonotonic { current, scheduled });
    }
    let device_start = fn64_abi::copy_device_trace().len();
    fn64_abi::advance_virtual_time(scheduled);
    let observed = fn64_abi::sim_time();
    if observed != scheduled {
        return Err(ViBoundaryError::WrongCommittedCycle {
            expected: scheduled,
            observed,
        });
    }
    let device_trace = fn64_abi::copy_device_trace();
    let committed_vi = device_trace[device_start..].iter().any(|event| {
        event.at.get() == scheduled
            && matches!(event.kind, fn64_runtime::DeviceTraceKind::ViInterrupt)
    });
    if !committed_vi {
        return Err(ViBoundaryError::MissingViInterrupt { cycle: scheduled });
    }
    let program_snapshot = capture_program_evidence(descriptor);
    #[cfg(feature = "recomp-rs")]
    let function_execution_destinations = copy_function_destinations_for_program(&program_snapshot);
    let fixed_cycle = FrozenFixedCycleObservations {
        physical_rdram_logical: fn64_abi::copy_registered_physical_rdram_logical(),
        audio_pcm_s16le: fn64_abi::copy_audio_digest_bytes(),
        trace: fn64_abi::copy_trace(),
        device_trace: device_trace.clone(),
        save_operations: fn64_abi::copy_save_operations(),
        controller_operations: fn64_abi::copy_controller_operations(),
        unsupported_events: fn64_runtime::copy_unsupported_events(),
    };
    Ok(CommittedViBoundary {
        cycle: scheduled,
        resume_epoch: fn64_abi::executor_resume_epoch(),
        trace_events: fn64_abi::copy_trace().len(),
        device_trace_events: device_trace.len(),
        save_operation_events: fn64_abi::copy_save_operations().len(),
        controller_operation_events: fn64_abi::copy_controller_operations().len(),
        rsp_rdp_observations: fn64_abi::copy_rsp_rdp_observations(),
        native_execution_destinations: fn64_abi::copy_native_execution_destinations(),
        #[cfg(feature = "recomp-rs")]
        function_execution_destinations,
        #[cfg(feature = "recomp-rs")]
        block_execution_destinations: fn64_abi::recompiled::copy_block_execution_destinations(),
        device_snapshot: fn64_abi::device_evidence_snapshot(),
        executor_snapshot: fn64_abi::executor_control_evidence_snapshot(),
        host_snapshot: fn64_abi::host_evidence_snapshot(),
        program_snapshot,
        platform,
        windows_version,
        render_snapshot: fn64_abi::render_environment_evidence_snapshot(),
        fixed_cycle,
    })
}

impl CommittedViBoundary {
    pub const fn cycle(&self) -> u64 {
        self.cycle
    }

    pub(crate) fn validate_unconsumed(&self) -> Result<(), ViBoundaryError> {
        let unchanged = fn64_abi::sim_time() == self.cycle
            && fn64_abi::executor_resume_epoch() == self.resume_epoch
            && fn64_abi::copy_trace().len() == self.trace_events
            && fn64_abi::copy_device_trace().len() == self.device_trace_events
            && fn64_abi::copy_save_operations().len() == self.save_operation_events
            && fn64_abi::copy_controller_operations().len() == self.controller_operation_events
            // Count, not contents. This check asks only whether anything
            // advanced since the boundary was committed, which is what every
            // sibling line above asks with `.len()`. The history only grows
            // within a ROM load, so a count detects an advance exactly as a
            // deep compare does -- while a deep compare also CLONES the whole
            // vector on every VI boundary, which is O(n) per field against an
            // n that grows ~2.8/field. That is quadratic over a session and is
            // the shape behind `pump_ms` climbing 12.7 -> 29.1 ms within one
            // windowed run. `into_evidence` below still carries the full
            // ordered sequence, so the release gate is unaffected.
            && fn64_abi::rsp_rdp_observation_count() == self.rsp_rdp_observations.len()
            && fn64_abi::copy_native_execution_destinations() == self.native_execution_destinations
            && {
                #[cfg(feature = "recomp-rs")]
                {
                    copy_function_destinations_for_program(&self.program_snapshot)
                        == self.function_execution_destinations
                        && fn64_abi::recompiled::copy_block_execution_destinations()
                            == self.block_execution_destinations
                }
                #[cfg(not(feature = "recomp-rs"))]
                {
                    true
                }
            };
        if unchanged {
            Ok(())
        } else {
            Err(ViBoundaryError::GuestStateAdvanced)
        }
    }

    pub(crate) fn into_evidence(self) -> Result<CommittedEvidence, ViBoundaryError> {
        self.validate_unconsumed()?;
        Ok((
            self.device_snapshot,
            self.executor_snapshot,
            self.host_snapshot,
            self.program_snapshot,
            FrozenExecutionDestinations {
                native: self.native_execution_destinations,
                #[cfg(feature = "recomp-rs")]
                function: self.function_execution_destinations,
                #[cfg(feature = "recomp-rs")]
                block: self.block_execution_destinations,
            },
            self.rsp_rdp_observations,
            self.platform,
            self.windows_version,
            self.render_snapshot,
            self.fixed_cycle,
        ))
    }

    #[cfg(test)]
    pub(crate) fn synthetic_for_test(cycle: u64) -> Self {
        Self {
            cycle,
            resume_epoch: fn64_abi::executor_resume_epoch(),
            trace_events: fn64_abi::copy_trace().len(),
            device_trace_events: fn64_abi::copy_device_trace().len(),
            save_operation_events: fn64_abi::copy_save_operations().len(),
            controller_operation_events: fn64_abi::copy_controller_operations().len(),
            rsp_rdp_observations: fn64_abi::copy_rsp_rdp_observations(),
            native_execution_destinations: fn64_abi::copy_native_execution_destinations(),
            #[cfg(feature = "recomp-rs")]
            function_execution_destinations: Vec::new(),
            #[cfg(feature = "recomp-rs")]
            block_execution_destinations: fn64_abi::recompiled::copy_block_execution_destinations(),
            device_snapshot: fn64_abi::device_evidence_snapshot(),
            executor_snapshot: fn64_abi::executor_control_evidence_snapshot(),
            host_snapshot: fn64_abi::host_evidence_snapshot(),
            program_snapshot: capture_program_evidence(Some(ReleaseProgramDescriptor::NoProgram)),
            platform: release_host_platform().expect("test platform must be release-supported"),
            windows_version: test_release_windows_version(),
            render_snapshot: fn64_abi::render_environment_evidence_snapshot(),
            fixed_cycle: FrozenFixedCycleObservations {
                physical_rdram_logical: fn64_abi::copy_registered_physical_rdram_logical(),
                audio_pcm_s16le: fn64_abi::copy_audio_digest_bytes(),
                trace: fn64_abi::copy_trace(),
                device_trace: fn64_abi::copy_device_trace(),
                save_operations: fn64_abi::copy_save_operations(),
                controller_operations: fn64_abi::copy_controller_operations(),
                unsupported_events: fn64_runtime::copy_unsupported_events(),
            },
        }
    }
}

impl PresentationReleaseBoundary {
    pub const fn new(cycle: u64) -> Self {
        Self { cycle }
    }

    pub const fn matches(self, arrival: ReleaseCycleArrival, observed_cycle: u64) -> bool {
        matches!(arrival, ReleaseCycleArrival::HostAdvanceCommitted) && observed_cycle == self.cycle
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationDiscovery {
    floor: u64,
}

impl PresentationDiscovery {
    pub const fn floor(self) -> u64 {
        self.floor
    }

    pub const fn matches(
        self,
        arrival: ReleaseCycleArrival,
        host_cycle: u64,
        presentation_cycle: u64,
    ) -> bool {
        matches!(arrival, ReleaseCycleArrival::HostAdvanceCommitted)
            && host_cycle >= self.floor
            && presentation_cycle == host_cycle
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PresentationDiscoveryError {
    #[error(
        "OOT_RELEASE_DISCOVER_PRESENTATION_AFTER must be an unsigned guest cycle, got {0:?}"
    )]
    InvalidFloor(String),
    #[error(
        "OOT_RELEASE_DISCOVER_PRESENTATION_AFTER cannot be combined with quiescence discovery, OOT_RELEASE_GATE_CYCLE, or OOT_RELEASE_REPORT"
    )]
    ConflictsWithReleaseMode,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{name} is present but is not valid Unicode")]
pub struct ReleaseEnvError {
    name: &'static str,
}

pub fn parse_release_env_value(
    name: &'static str,
    value: Option<std::ffi::OsString>,
) -> Result<Option<String>, ReleaseEnvError> {
    value
        .map(|raw| raw.into_string().map_err(|_| ReleaseEnvError { name }))
        .transpose()
}

pub fn parse_presentation_discovery(
    discovery_floor: Option<&str>,
    quiescent_discovery_present: bool,
    release_gate_cycle: Option<&str>,
    release_report_present: bool,
) -> Result<Option<PresentationDiscovery>, PresentationDiscoveryError> {
    let Some(raw) = discovery_floor else {
        return Ok(None);
    };
    if quiescent_discovery_present || release_gate_cycle.is_some() || release_report_present {
        return Err(PresentationDiscoveryError::ConflictsWithReleaseMode);
    }
    let floor = raw
        .parse::<u64>()
        .map_err(|_| PresentationDiscoveryError::InvalidFloor(raw.to_owned()))?;
    Ok(Some(PresentationDiscovery { floor }))
}


pub use fn64_boot_harness::{native_program_archives_sha256, DrainDecision, DEFAULT_RDRAM_SIZE};

#[cfg(test)]
mod tests;
