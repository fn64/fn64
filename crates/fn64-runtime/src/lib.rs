//! fn64-runtime: the core, pure-Rust half of fn64.
//!
//! See `docs/DESIGN.md` (workspace root) sections 1-3 for the architecture
//! this crate implements: the rdram ownership model, the `RdramAddr`
//! translation newtype, and `OSMesgQueue` semantics. This crate has zero
//! knowledge of `fn64-abi`'s extern "C" surface or `fn64-rt64`'s C++
//! interop — it is deliberately the independently-testable core.
//!
//! Design provenance for every non-obvious semantic choice below is cited
//! inline; see `docs/DESIGN.md` section 6 for the full provenance table.

pub mod boot_globals;
pub mod clock;
pub mod device;
pub mod device_history;
mod diag_env;
pub mod diagnostics;
pub mod dpc_schedule;
pub mod executor;
mod executor_census;
#[cfg(feature = "field-costs")]
pub mod field_costs;
pub mod mesgqueue;
pub mod mmio;
pub mod multiplayer;
pub mod overlay;
pub mod peripherals;
pub mod pfs;
pub mod pi_blocks;
pub mod rdram;
pub mod rom;
pub mod rsp;
pub mod save;
pub mod si;
pub mod state_codec;
pub mod thread;
pub mod timer;
mod cache_model;
mod timing;
pub use cache_model::CacheModel;
pub use timing::TimingRevision;
pub mod timing_census;
pub mod rcp_trace;
pub mod trace;
pub mod transfer_pak;
pub mod tv;
pub mod unsupported;
pub mod vi;
pub mod voice;

pub use boot_globals::{
    install_ipl3_stage2, CicIdStore, Ipl3Build, Ipl3PiExit, Ipl3SpExit, Ipl3Stage2, IplBootGlobals,
    IplResetType, CART_ROM_KSEG1_BASE, IPL3_ROM_END,
    IPL3_ROM_START,
    CIC_6105_MEM_SIZE_ADDR, OS_CIC_ID_ADDR, OS_MEM_SIZE_ADDR, OS_RESET_TYPE_ADDR, OS_ROM_BASE_ADDR,
    OS_ROM_TYPE_ADDR, OS_VERSION_ADDR,
    OS_TV_TYPE_ADDR,
};
pub use thread::is_coroutine_forced_unwind;
pub use clock::{EmulatedInstant, OsTime};
pub use device::{
    AiDmaAdmission, AiDmaId, AiDmaRequest, AiDmaStart, Cycles, DeviceEvidenceSnapshot,
    DeviceFabric, DeviceFault, DeviceMmioWriteEffect, DeviceNotification, DeviceSnapshot,
    DeviceTraceEvent, DeviceTraceKind, DeviceTraceSummary, DpFullSyncSchedule,
    DpcRetirementCompletion, DpcRetirementTicket, DpcSubmission, DpcSubmissionSource,
    FabricQEvAudit, FabricQuietSnapshot, FixedPiTiming, InterruptOccurrence, InterruptSource, MmioAddr, PendingAiSnapshot,
    PendingDpcPublication, PendingDpcRetirement, PendingDpcSnapshot, PendingPiSnapshot,
    PendingPifExecution,
    PendingSiSnapshot, PendingSpDmaSnapshot, PiDmaRequest, PiDomain, PiDomainTiming, PiTimingModel,
    PifControlCommand, PreparedHostInterruptService, QueuedAiSnapshot,
    RcpPiTiming, RcpTaskCompletion, RcpTaskCompletionPlan, RspExecutionState,
    ScheduledDeviceEventKind, ScheduledDeviceEventSnapshot, ServicedHostInterrupt, SiDmaKind,
    SiDmaRequest, SpDmaDirection, SpDmaReadback, SpDmaRequest, SpHaltWait, SpYieldResponse, AI_DMA_CARRY_PAGE_BYTES,
    AI_DMA_CARRY_PAGE_MASK, AI_DRAM_ADDR_MASK, AI_LEN_MASK,
    DPC_STATUS_CLEAR_CLOCK_COUNTER_COMMAND,
    DPC_STATUS_CLEAR_CMD_COUNTER_COMMAND, DPC_STATUS_CLEAR_PIPE_COUNTER_COMMAND,
    DPC_STATUS_CLEAR_TMEM_COUNTER_COMMAND, DPC_STATUS_CMD_BUSY, DPC_STATUS_DMA_BUSY,
    DPC_STATUS_END_VALID, DPC_STATUS_FLUSH, DPC_STATUS_FREEZE, DPC_STATUS_START_VALID,
    DPC_STATUS_XBUS_DMEM_DMA, PI_STATUS_DMA_BUSY, PI_STATUS_ERROR, PI_STATUS_INTERRUPT,
    PI_STATUS_IO_BUSY, SP_CLR_YIELD,
    SP_CLR_YIELDED, SP_SET_YIELD, SP_SET_YIELDED, SP_STATUS_BROKE, SP_STATUS_DMA_BUSY,
    SP_STATUS_DMA_FULL, SP_STATUS_HALT, SP_STATUS_INTERRUPT_ON_BREAK, SP_STATUS_SIGNAL_0,
    SP_STATUS_SIGNAL_1, SP_STATUS_SINGLE_STEP, SP_STATUS_YIELD, SP_STATUS_YIELDED,
};
pub use diagnostics::{debug_send_diagnostics, DebugSendDiagnostics};
pub use dpc_schedule::{
    DpcAdvance, DpcBackendQuantumAck, DpcBackendQuantumRequest, DpcBackendQuantumStatus,
    DpcCommandIngestedReceipt, DpcCursor, DpcEffectsVisibleReceipt, DpcExternalWorkStage,
    DpcQuantumId, DpcQuantumPlan, DpcScheduleError, DpcScheduledExecution, DpcScheduledPhase,
    DpcTransactionId, DpcTwoStageAdvance, DpcTwoStageBarrierPlan, DpcTwoStageExecution,
    DpcTwoStagePhase, DpcTwoStageScheduleError, DpcTwoStageWorkReceipt,
};
pub use executor::{
    EventRegistrationEvidenceSnapshot, Executor, ExecutorControlEvidenceSnapshot,
    ExecutorControlInvariantError, ExecutorQueueEvidenceSnapshot, ExecutorQuietSnapshot,
    ExecutorRunningEvidenceSnapshot,
    ExternalEvent, GuestCrashState, GuestKernel, HostKernel, HostKernelAdapterProfile, HostKernelServiceClass,
    HostKernelWorkEvidenceSnapshot, KernelAuthority, KernelAuthorityEvidenceSnapshot,
    LogicalThreadSwitch, PendingResumeEvidenceSnapshot, PreparedHostKernelWork, ProcessExitSummary,
    RdramRegistrationEvidenceSnapshot, RecvMesgOutcome, SendMesgOutcome, ServicedHostKernelWork,
    SessionTeardownSummary, StoppedWaitEvidenceSnapshot, StoppedWaitKindEvidenceSnapshot,
    ThreadEvidenceSnapshot,
};
pub use executor_census::{
    ExecutorCheckpointChargeCensus, ExecutorThreadYieldCensus, ExecutorYieldCensusOverflow,
    ExecutorYieldCensusReport, ExecutorYieldCensusSnapshot, ExecutorYieldCensusTotals,
    EXECUTOR_YIELD_CENSUS_ENV, EXECUTOR_YIELD_CENSUS_THREAD_LIMIT, RESUME_KIND_NAMES,
    YIELD_KIND_NAMES,
};
pub use mesgqueue::{
    BlockedReceiverEvidenceSnapshot, BlockedSenderEvidenceSnapshot, Mesg, MesgQueue,
    MesgQueueActivity, MesgQueueEvidenceSnapshot, RecvResult, SendPlacement, SendResult,
    WaiterPriority,
};
pub use mmio::{
    is_mmio_offset, AiRegs, MmioError, MmioSpace, AI_STATUS_BUSY, AI_STATUS_ENABLED,
    AI_STATUS_FULL, RDRAM_MMIO_WINDOW_END, RDRAM_MMIO_WINDOW_START, RDRAM_RCP_MMIO_END,
};
pub use multiplayer::{
    bounded_input_loopback, AuthoritativeControllerPolls, BrokerConfigError, BrokerSubmitError,
    BrokeredInputSource, CommittedControllerPoll, ControllerInputSource, ControllerInputWait,
    ControllerPollError, ControllerPollOrdinal, ControllerPort, ControllerPortError,
    ControllerPortSet, ControllerReadOrdinal, DeterministicInputBroker, InputBundle,
    InputBundleError, InputDelay, InputIngress, InputMailboxError, InputPollRequest,
    InputRecording, InputRecordingError, InputSourceError, NetplaySessionId, PollAdmission,
    DesyncReport, LockstepDesyncError, LockstepDigestTracker, LockstepPollDigest, LockstepSessionConfig,
    LockstepSessionError, LoopbackLockstepSession, RecordingInputSource, ReplayInputSource,
    SimulationStateDigest, SubmitDisposition,
};
pub use multiplayer::transport::{
    DatagramDiscard, LoopbackUdpTransport, UdpRetryPolicy, UdpTransportError, UdpTransportEvent,
    UdpTransportStats,
};
pub use multiplayer::wire::{
    DisconnectReason, HandshakeConfig, HandshakeMismatch, InputBundleDatagram, NetplayPeer,
    PollDigestDatagram, PortOwnership, ReliableDatagramKind, SimulationPolicyDigest, WireDatagram,
    WireDecodeError, MAX_NETPLAY_DATAGRAM_SIZE, NETPLAY_PROTOCOL_VERSION, NETPLAY_WIRE_MAGIC,
};
pub use overlay::{
    FuncEntry, FuncEntryEvidenceSnapshot, Section, SectionEvidenceSnapshot, SectionIndex,
    SectionLoadEvidenceSnapshot, SectionRegistry, SectionRegistryEvidenceSnapshot,
    StaticMirrorEvidenceSnapshot, StaticStorageEndEvidenceSnapshot,
};
pub use peripherals::{
    ControllerOperationDevice, ControllerOperationEvent, ControllerOperationKind, Peripherals,
    PeripheralsEvidenceSnapshot,
};
pub use pfs::{
    ControllerPak, ControllerPakBankCount, ControllerPakEvidenceSnapshot, PfsError, PfsKey,
    PfsNoteEvidenceSnapshot, PfsState,
};
pub use rdram::{
    with_physical_rdram_read, PhysicalRdramRead, Rdram, RdramAddr, RdramPtr, RdramView,
    RdramViewMut,
};
pub use rom::{
    DefaultSramDom2DmaHandler, DmaCompletion, DmaMemory, DmaWriterChannel, InMemoryRom,
    PendingEepromWriteSnapshot, PiDeviceAddress, PiDma, PiDmaError, PiDom2DmaHandler,
    PiDom2DmaHandling, ProcessDmaMemory, RomStorage,
};
pub use rsp::{
    OsTaskHeader, RspMemAddr, RspMemory, RspMemoryBank, RspMemoryError, RawKickAdmission, TaskLog,
    TaskStartCounts, TaskStartOrigin, M_AUDTASK, M_GFXTASK, OS_TASK_DMEM_OFFSET, OS_TASK_YIELDED,
    RSP_MEMORY_BANK_SIZE,
};
pub use save::{
    load_mbc3_battery_sidecar, store_mbc3_battery_sidecar, EepromError, EepromKind, EepromStatus,
    FileSaveStorage, InMemorySaveStorage, Mbc3BatteryFileError, SaveOperationEvent,
    SaveOperationKind, SaveStorage, SaveType, EEPROM_WRITE_CYCLES,
};
pub use si::{
    AccessoryLink, ContInput, PifEvidenceSnapshot, PifModel, PortState, RumbleError, SwapAccessory,
    CONT_ABSENT, CONT_CARD_ON, CONT_CARD_PULL, CONT_TYPE_STANDARD,
};
pub use thread::{
    is_idle_drain_priority, CheckpointPreemption, GameThread, Priority, Resume, RunToken,
    ThreadState, Yield,
    BOOTSTRAP_THREAD_PRIORITY, OS_PRIORITY_IDLE,
};
pub use thread::{SavedRcpInterruptMask, ThreadRcpInterruptMaskEvidenceSnapshot};
pub use timer::{TimerEvidenceSnapshot, TimerId, TimerWheel, TimerWheelEvidenceSnapshot};
pub use trace::{
    DmaDirection, QueueOpKind, SwitchReason, TaskKind, ThreadId, TraceEvent, TraceKind, TraceLog,
};
pub use transfer_pak::{
    GameBoyCartridgeEvidenceSnapshot, GameBoyMapperEvidenceSnapshot, HostUnixNanos,
    Mbc3BatteryMetadata, Mbc3BatteryMetadataError, Mbc3BatteryRestore, TransferPak,
    TransferPakError, TransferPakEvidenceSnapshot, TransferPakStatus, MBC3_BATTERY_METADATA_LEN,
    TRANSFER_PAK_BLOCK_SIZE,
};
pub use tv::{TvType, UnknownRomDestinationCode, CPU_CLOCK_HZ};
pub use unsupported::{
    arm_unsupported_events, arm_unsupported_events_with_run_identity,
    complete_unsupported_observation, copy_unsupported_events, record_unsupported_event,
    reset_unsupported_events, unsupported_events_armed, unsupported_journal_error,
    UnsupportedDisposition, UnsupportedEvent, UnsupportedSubsystem,
    UNSUPPORTED_INSTRUMENTATION_SCHEMA, UNSUPPORTED_INSTRUMENTATION_SHA256,
};
pub use vi::{
    PendingViFade, RetraceSchedule, RetraceScheduleEvidenceSnapshot, ViEvidenceSnapshot, ViState,
};
pub use voice::{VoiceData, VoiceError, VoiceEvidenceSnapshot, VoiceUnit};
